"""Retained account features with `--serve --stock-cpa` actually on (StockCPA built from the env, not `cpa = object()`).

Unit part: the real AccountInject in stock mode, synthetic identities, no network.
End-to-end part (STOCK_FEATURES_E2E=1, loopback-only namespace with private /etc/hosts and nsswitch):
the real launcher-started mitmdump in stock mode, the real stock CPA (CPA_BIN, started by cc-stock-cpa) on
127.0.0.1:18978 with its provider rows on a synthetic model upstream at 127.0.0.1:18979, a synthetic
TLS api.anthropic.com / bridge.claudeusercontent.com on 127.0.0.1:443, a synthetic cswap package, and
optionally the real `claude` client (TEST_CLAUDE_BIN) launched by `claude-accounts --via`.
"""

import asyncio
import datetime
import hashlib
import importlib.util
import json
import os
import socket
import ssl
import subprocess
import sys
import threading
import time
import urllib.error
import urllib.request
from pathlib import Path
from types import SimpleNamespace

import pytest
import stock_cpa_server_test as server_test
from mitmproxy import http, websocket
from mitmproxy.test import tflow

ROOT = Path(__file__).parents[1]
SCRIPTS = Path(os.environ.get("STOCK_FEATURES_SCRIPTS") or ROOT / "scripts")  # a scratch copy, to try a fix proposal
spec = importlib.util.spec_from_file_location("account_inject_stock", SCRIPTS / "account_inject.py")
module = importlib.util.module_from_spec(spec)
spec.loader.exec_module(module)

MAIN, WORK, OFF = "main@example.com", "work@example.com", "off@example.com"
SLOTS = {MAIN: "1", WORK: "2", OFF: "3"}
UUIDS = {"1": "11111111-1111-4111-8111-111111111111", "2": "22222222-2222-4222-8222-222222222222",
         "3": "33333333-3333-4333-8333-333333333333"}
TOKENS = {"1": "synthetic-main-access", "2": "synthetic-work-access", "3": "synthetic-off-access"}
MODELS = ["gpt-6-sol", "gpt-6.1-sol", "glm-5.4", "claude-sonnet-5-5"]
API_KEY = "ccp-synthetic-issued-key-0001"
CPA_PORT, MOCK_PORT = 18978, server_test.MOCK_PORT


def write_private(path, text):
    path.parent.mkdir(mode=0o700, parents=True, exist_ok=True)
    path.write_text(text)
    path.chmod(0o600)
    return path


def client_key(home):
    state = home / ".local/state/cc-stock-cpa"
    state.mkdir(mode=0o700, parents=True, exist_ok=True)
    key = "c" * 40
    write_private(state / "client", key)
    return key


def accounts_file(path, **extra):
    data = {"accounts": SLOTS, "main": MAIN, "disabled": [OFF],
            "api_keys": [{"name": "sdk", "sha256": hashlib.sha256(API_KEY.encode()).hexdigest()}], **extra}
    return write_private(path, json.dumps(data))


@pytest.fixture
def stock(tmp_path, monkeypatch):
    monkeypatch.setenv("HOME", str(tmp_path))
    key = client_key(tmp_path)
    monkeypatch.setenv("CCP_STOCK_CPA_MODELS", json.dumps(MODELS))
    fetched = []
    monkeypatch.setattr(module, "slot_token", lambda slot: fetched.append(slot) or (TOKENS[slot], time.time() * 1000 + 3_600_000))
    if hasattr(module, "cswap_uuid"):
        monkeypatch.setattr(module, "cswap_uuid", lambda slot: UUIDS[slot])
    else:  # deployed 98a40f7: identity() reads cswap directly
        pylib, store = fake_cswap(tmp_path)
        for name in [m for m in sys.modules if m == "claude_swap" or m.startswith("claude_swap.")]:
            monkeypatch.delitem(sys.modules, name)
        monkeypatch.syspath_prepend(str(pylib))
        monkeypatch.setenv("FAKE_CSWAP_ROOT", str(store))
    monkeypatch.setattr(module, "renew_in_background", lambda *a: pytest.fail("legacy renewal in stock mode"))
    inject = module.AccountInject()
    inject.read_accounts(accounts_file(tmp_path / "accounts.json"))
    return SimpleNamespace(inject=inject, key=key, fetched=fetched)


def flow_for(method, url, authorization=None, body=None, headers=()):
    flow = tflow.tflow()
    h = dict(headers)
    if authorization:
        h["Authorization"] = authorization
    flow.request = http.Request.make(method, url, json.dumps(body).encode() if body is not None else b"", h)
    return flow


def run(inject, flow):
    inject.requestheaders(flow)
    if flow.response is None:
        inject.request(flow)
    return flow


def test_stock_mode_is_constructed_from_the_environment(stock):
    assert type(stock.inject.cpa).__name__ == "StockCPA"
    assert stock.inject.cpa.client == "Bearer " + stock.key
    flow = run(stock.inject, flow_for("GET", "https://api.anthropic.com/v1/models"))
    ids = {row["id"] for row in json.loads(flow.response.content)["data"]}
    assert {"gpt-6.1-sol", "sol", "glm-5.4"} <= ids
    assert stock.fetched == []  # no login is lent for a stock listing


@pytest.mark.parametrize("path", ["/api/oauth/profile", "/api/oauth/usage", "/api/oauth/account/settings",
                                  "/api/frame/frames?limit=5", "/api/claude_cli/bootstrap", "/v1/code/sessions"])
def test_account_endpoints_get_each_identitys_own_login_and_never_reach_stock(stock, path):
    for alias in (MAIN, WORK):
        flow = run(stock.inject, flow_for("GET", "https://api.anthropic.com" + path, f"Bearer proxy-account-{alias}",
                                          headers={module.POOL_HEADER: "forged", module.SESSION_MODEL_HEADER: "x"}))
        assert flow.response is None and flow.request.host == "api.anthropic.com" and flow.request.port == 443
        assert flow.request.headers["authorization"] == "Bearer " + TOKENS[SLOTS[alias]]
        assert module.POOL_HEADER not in flow.request.headers and module.SESSION_MODEL_HEADER not in flow.request.headers
        assert flow.metadata["account_login"] == alias and "stock_inference" not in flow.metadata


def test_unknown_and_malformed_placeholders_are_refused_locally(stock):
    for auth in ("Bearer proxy-account-nobody@example.com", "Bearer proxy-account-main@example.com+bogus"):
        flow = run(stock.inject, flow_for("GET", "https://api.anthropic.com/api/oauth/profile", auth))
        assert flow.response.status_code == 401 and b"synthetic-" not in flow.response.content


def test_remote_control_owner_and_private_mode(stock):
    rc = f"Bearer proxy-account-{WORK}+rc={MAIN}"
    sessions = run(stock.inject, flow_for("POST", "https://api.anthropic.com/v1/code/sessions", rc, {}))
    assert sessions.request.headers["authorization"] == "Bearer " + TOKENS["1"]
    usage = run(stock.inject, flow_for("GET", "https://api.anthropic.com/api/oauth/usage", rc))
    assert usage.request.headers["authorization"] == "Bearer " + TOKENS["2"]
    private = run(stock.inject, flow_for("POST", "https://api.anthropic.com/v1/code/sessions",
                                         f"Bearer proxy-account-{MAIN}+private", {}))
    assert "authorization" not in private.request.headers and private.metadata["account_private"] is True


def inference(alias="main@example.com", path="/v1/messages?beta=true", model="sol-high-fast", host="api.anthropic.com"):
    body = {"model": model, "max_tokens": 8, "stream": True, "metadata": {"user_id": "private-canary"},
            "messages": [{"role": "user", "content": "hi"}]}
    return flow_for("POST", f"https://{host}{path}", f"Bearer proxy-account-{alias}+chromes", body,
                    {module.SESSION_HEADER: "s1", module.POOL_HEADER: "forged", "Cookie": "private-canary"})


@pytest.mark.parametrize("path", ["/v1/messages?beta=true", "/v1/messages/count_tokens?beta=true"])
def test_inference_goes_only_to_the_loopback_gateway_without_account_material(stock, path):
    flow = run(stock.inject, inference(WORK, path))
    assert flow.response is None
    assert flow.request.url == f"http://127.0.0.1:{CPA_PORT}{path.split('?')[0]}"
    assert dict(flow.request.headers) == {"host": f"127.0.0.1:{CPA_PORT}", "content-type": "application/json",
                                          "anthropic-version": "2023-06-01", "authorization": "Bearer " + stock.key,
                                          "content-length": str(len(flow.request.content))}
    body = json.loads(flow.request.content)
    assert body["model"] == "gpt-6.1-sol(high)" and body["service_tier"] == "priority" and "metadata" not in body
    assert stock.fetched == []  # inference never fetches a Claude login in stock mode


@pytest.mark.parametrize("fallbacks", ["default", [{"model": "claude-sonnet-5"}]])
def test_claude_default_fallback_is_implicit(stock, fallbacks):
    flow = inference(model="claude-sonnet-5-5")
    flow.request.content = json.dumps({**json.loads(flow.request.content), "fallbacks": fallbacks}).encode()
    run(stock.inject, flow)
    assert flow.response is None and flow.request.port == CPA_PORT
    forwarded = json.loads(flow.request.content)
    if fallbacks == "default":
        assert "fallbacks" not in forwarded
    else:
        assert forwarded["fallbacks"] == fallbacks


def test_mcp_tool_search_history_reaches_the_gateway(stock):
    """Claude Code defers every MCP tool (artifacts, Chrome) behind ToolSearch, whose result is a tool_reference."""
    flow = inference(model="sol-high")
    body = json.loads(flow.request.content)
    body["tools"] = [{"name": "mcp__account-artifacts__list_artifacts", "defer_loading": True, "input_schema": {"type": "object"}}]
    body["messages"] += [
        {"role": "assistant", "content": [{"type": "tool_use", "id": "t1", "name": "ToolSearch", "input": {"query": "select:x"}}]},
        {"role": "user", "content": [{"type": "tool_result", "tool_use_id": "t1", "content": [
            {"type": "tool_reference", "tool_name": "mcp__account-artifacts__list_artifacts"}]}]}]
    flow.request.content = json.dumps(body).encode()
    run(stock.inject, flow)
    assert flow.response is None, flow.response and flow.response.content
    assert "mcp__account-artifacts__list_artifacts" in flow.request.content.decode()
    opaque = inference(model="sol-high")
    body["messages"][-1]["content"][0]["content"] = [{"type": "web_search_result", "encrypted_content": "opaque-canary"}]
    opaque.request.content = json.dumps(body).encode()
    run(stock.inject, opaque)
    assert opaque.response.status_code == 400 and opaque.request.port != CPA_PORT  # opaque server content is never relayed


@pytest.mark.parametrize("tool", [
    {"type": "tool_definition", "definition": {"name": "Yield", "description": "d", "input_schema": {"type": "object"}}},
    {"type": "tool_reference", "name": "Yield"}])
def test_tool_gained_mid_session_does_not_kill_the_conversation(stock, tool):
    """Claude Code records a new tool as a system-turn tool_addition; it stays in the history for good."""
    flow = inference(model="glm-5.4")
    body = json.loads(flow.request.content)
    body["tools"] = [{"name": "Read", "input_schema": {"type": "object"}}]
    if tool["type"] == "tool_reference":
        body["tools"].append({"name": "Yield", "defer_loading": True, "input_schema": {"type": "object"}})
    body["messages"] += [{"role": "system", "content": [{"type": "tool_addition", "tool": tool}]}] * 2
    flow.request.content = json.dumps(body).encode()
    run(stock.inject, flow)
    assert flow.response is None, flow.response and flow.response.content
    sent = json.loads(flow.request.content)
    assert [t["name"] for t in sent["tools"]] == ["Read", "Yield"] and "defer_loading" not in sent["tools"][1]
    assert "tool_addition" not in json.dumps(sent["messages"])


def test_refusal_names_its_cause(stock):
    flow = inference(model="unknown-model")
    run(stock.inject, flow)
    assert b"unknown-model" in flow.response.content


def test_inference_refusals(stock):
    for flow, status in ((inference("nobody@example.com"), 401), (inference(OFF), 401),
                         (inference(host="evil.example.com"), 400), (inference(model="unknown-model"), 400)):
        run(stock.inject, flow)
        assert flow.response.status_code == status, flow.request.url
        assert flow.request.host != "127.0.0.1" or status == 400 and flow.response is not None


def test_issued_api_keys_still_gate_stock_listing_and_inference(stock):
    bad = flow_for("GET", "https://api.anthropic.com/v1/models", headers={"x-api-key": "ccp-wrong"})
    assert run(stock.inject, bad).response.status_code == 401
    good = inference()
    good.request.headers.pop("authorization")
    good.request.headers["x-api-key"] = API_KEY
    run(stock.inject, good)
    assert good.response is None and good.request.port == CPA_PORT and good.metadata["api_key"] == "sdk"
    assert API_KEY not in str(good.request.headers)


def bridge_flow(uuid, token, client_type="claude-code"):
    flow = tflow.tflow()
    flow.request = http.Request.make("GET", f"https://bridge.claudeusercontent.com/chrome/{uuid}", headers={"Upgrade": "websocket"})
    flow.websocket = websocket.WebSocketData()
    frame = {"type": "connect", "client_type": client_type, "oauth_token": token}
    flow.websocket.messages.append(websocket.WebSocketMessage(1, True, json.dumps(frame).encode()))
    return flow


def test_native_chrome_connect_is_bound_to_each_identity(stock):
    for alias in (MAIN, WORK):
        flow = bridge_flow(UUIDS[SLOTS[alias]], f"proxy-account-{alias}")
        stock.inject.websocket_message(flow)
        assert json.loads(flow.websocket.messages[-1].text)["oauth_token"] == TOKENS[SLOTS[alias]]
        assert flow.metadata["chrome_authenticated"] is True
    crossed = bridge_flow(UUIDS["1"], f"proxy-account-{WORK}")
    stock.inject.websocket_message(crossed)
    assert crossed.websocket.messages[-1].dropped and crossed.error is not None


def test_chrome_selection_and_own_login_start_the_bridge_under_stock(stock):
    started = []
    stock.inject.chrome = SimpleNamespace(start=lambda flow, alias, selected=None: started.append((alias, selected)),
                                          message=lambda flow: False, end=lambda flow: None, close=lambda: None)
    flow = bridge_flow(UUIDS["1"], f"proxy-account-{MAIN}+chrome={WORK}")
    stock.inject.websocket_message(flow)
    assert started == [(MAIN, WORK)]
    own = bridge_flow(UUIDS["2"], "sk-ant-oat01-own-synthetic")
    stock.inject.websocket_message(own)
    assert own.metadata["chrome_pending_alias"] == WORK
    assert json.loads(own.websocket.messages[-1].text)["oauth_token"] == "sk-ant-oat01-own-synthetic"
    own.websocket.messages.append(websocket.WebSocketMessage(1, False, json.dumps({"type": "paired"}).encode()))
    stock.inject.chrome.message = lambda flow: False
    stock.inject.websocket_message(own)
    assert started[-1] == (WORK, None) and own.metadata["chrome_authenticated"] is True


def test_rejected_login_under_stock_is_dropped_but_never_renewed(stock):
    flow = run(stock.inject, flow_for("GET", "https://api.anthropic.com/api/oauth/profile", f"Bearer proxy-account-{WORK}"))
    flow.response = http.Response.make(401, b"{}")
    stock.inject.responseheaders(flow)
    assert WORK not in stock.inject.cache  # fixture fails the test if any renewal thread starts


def test_shared_grants_mode_keeps_working_under_stock(stock):
    stale = []

    class Grants:
        def current(self, alias, hint):
            stale.append(hint)
            slot = SLOTS[alias]
            return json.dumps({"claudeAiOauth": {"accessToken": "grant-" + slot, "accountUuid": UUIDS[slot]}})

        def parse(self, credentials):
            return SimpleNamespace(access=json.loads(credentials)["claudeAiOauth"]["accessToken"],
                                   expires=time.time() * 1000 + 3_600_000)

        def token(self, alias, hint=None):
            login = self.parse(self.current(alias, hint))
            return login.access, login.expires

    inject = stock.inject
    inject.grants, inject.cache, inject.fetching = Grants(), {}, {}
    flow = run(inject, flow_for("GET", "https://api.anthropic.com/api/oauth/profile", f"Bearer proxy-account-{WORK}"))
    assert flow.request.headers["authorization"] == "Bearer grant-2" and inject.identity(WORK) == UUIDS["2"]
    flow.response = http.Response.make(401, b"{}")
    inject.responseheaders(flow)
    assert inject.stale[WORK] == "grant-2"
    again = run(inject, flow_for("GET", "https://api.anthropic.com/api/oauth/profile", f"Bearer proxy-account-{WORK}"))
    assert again.request.headers["authorization"] == "Bearer grant-2" and stale[-1] == "grant-2"


def launcher():
    import runpy

    return runpy.run_path(str(SCRIPTS / "claude-account-router"), run_name="router_under_test")


def test_serve_builds_a_stock_proxy_without_router_or_codex_grant(tmp_path, monkeypatch):
    monkeypatch.setenv("HOME", str(tmp_path))
    client_key(tmp_path)
    for name, value in {"CCP_GRANTS_CODEX_ACCOUNT": "c", "CCP_CODEX_AUTH_FILE": "/x", "CCP_GRANTS_DSN": "d",
                        "CCP_STOCK_CPA_MODELS": "stale"}.items():
        monkeypatch.setenv(name, value)
    g = launcher()
    started = []

    class Proc:
        def __init__(self, cmd, **kw):
            started.append((cmd, kw.get("env")))

        def poll(self):
            raise KeyboardInterrupt

        def terminate(self):
            pass

        def wait(self, timeout=None):
            return 0

    import runpy as rp

    real = rp.run_path
    monkeypatch.setattr(rp, "run_path", lambda p, *a, **k: {"catalog": lambda: MODELS} if p.endswith("account_cpa.py") else real(p, *a, **k))
    g["serve"].__globals__["subprocess"] = SimpleNamespace(Popen=Proc)
    g["serve"].__globals__["wait_listener"] = lambda *a, **k: None
    args = SimpleNamespace(accounts_file=accounts_file(tmp_path / "a.json"), port=18980, listen_host="127.0.0.1",
                           stock_cpa=True, via=None, via_ca=None, api_port=18981, remote_control_backend=None,
                           router_bin="/does-not-exist")
    state = tmp_path / "state"
    state.mkdir()
    try:
        g["serve"](args, state)
    except KeyboardInterrupt:
        pass
    assert len(started) == 1, "stock mode starts only mitmdump"
    cmd, env = started[0]
    assert cmd[0] == "mitmdump" and "--map-remote" not in cmd and "reverse:https://api.anthropic.com@18981" in cmd
    assert "bridge\\.claudeusercontent\\.com" in cmd[cmd.index("--allow-hosts") + 1]
    assert json.loads(env["CCP_STOCK_CPA_MODELS"]) == MODELS
    assert "CCP_GRANTS_CODEX_ACCOUNT" not in env and "CCP_CODEX_AUTH_FILE" not in env and env["CCP_GRANTS_DSN"] == "d"
    args.via, args.via_ca = "http://127.0.0.1:1", tmp_path
    with pytest.raises(ValueError, match="cascade"):
        g["serve"](args, state)


# ---------------------------------------------------------------- end to end ----

E2E = os.environ.get("STOCK_FEATURES_E2E") == "1"
FAKE_CSWAP = {
    "__init__.py": "",
    "oauth.py": "import json\n"
                "def extract_oauth_data(raw):\n"
                "    return (json.loads(raw) if isinstance(raw, str) else raw or {}).get('claudeAiOauth')\n"
                "def extract_access_token(raw):\n"
                "    return (extract_oauth_data(raw) or {}).get('accessToken')\n",
    "paths.py": "import os\nfrom pathlib import Path\n"
                "def get_backup_root():\n    return Path(os.environ['FAKE_CSWAP_ROOT'])\n",
    "switcher.py": "import json\nfrom types import SimpleNamespace\nfrom claude_swap.paths import get_backup_root\n"
                   "class ClaudeAccountSwitcher:\n"
                   "    def current_account_number(self):\n        return None\n"
                   "    def _get_sequence_data(self):\n        return json.loads((get_backup_root() / 'sequence.json').read_text())\n"
                   "    def _read_account_credentials_ex(self, slot, email):\n"
                   "        return (get_backup_root() / f'cred-{slot}.json').read_text(), None\n"
                   "    def consume_backup_grant(self, slot, email, raw):\n"
                   "        with (get_backup_root() / 'consumed').open('a') as f:\n            f.write(slot + '\\n')\n"
                   "        return SimpleNamespace(error='synthetic', credentials=None)\n",
}


def fake_cswap(root):
    pkg = root / "pylib/claude_swap"
    pkg.mkdir(parents=True)
    for name, text in FAKE_CSWAP.items():
        (pkg / name).write_text(text)
    store = root / "cswap"
    store.mkdir()
    (store / "sequence.json").write_text(json.dumps({"accounts": {
        slot: {"email": alias, "uuid": UUIDS[slot]} for alias, slot in SLOTS.items()}}))
    for slot, token in TOKENS.items():
        (store / f"cred-{slot}.json").write_text(json.dumps({"claudeAiOauth": {
            "accessToken": token, "expiresAt": int(time.time() * 1000) + 7_200_000, "scopes": ["user:inference"]}}))
    return root / "pylib", store


def make_ca(root):
    from cryptography import x509
    from cryptography.hazmat.primitives import hashes, serialization
    from cryptography.hazmat.primitives.asymmetric import ec
    from cryptography.x509.oid import NameOID

    now = datetime.datetime.now(datetime.UTC)
    ca_key, key = ec.generate_private_key(ec.SECP256R1()), ec.generate_private_key(ec.SECP256R1())
    ca_name = x509.Name([x509.NameAttribute(NameOID.COMMON_NAME, "synthetic test CA")])
    ca = (x509.CertificateBuilder().subject_name(ca_name).issuer_name(ca_name).public_key(ca_key.public_key())
          .serial_number(1).not_valid_before(now - datetime.timedelta(hours=1)).not_valid_after(now + datetime.timedelta(days=1))
          .add_extension(x509.BasicConstraints(ca=True, path_length=None), critical=True).sign(ca_key, hashes.SHA256()))
    hosts = ["api.anthropic.com", "bridge.claudeusercontent.com"]
    leaf = (x509.CertificateBuilder().subject_name(x509.Name([x509.NameAttribute(NameOID.COMMON_NAME, hosts[0])]))
            .issuer_name(ca_name).public_key(key.public_key()).serial_number(2)
            .not_valid_before(now - datetime.timedelta(hours=1)).not_valid_after(now + datetime.timedelta(days=1))
            .add_extension(x509.SubjectAlternativeName([x509.DNSName(h) for h in hosts]), critical=False)
            .sign(ca_key, hashes.SHA256()))
    pem = serialization.Encoding.PEM
    (root / "ca.pem").write_bytes(ca.public_bytes(pem))
    (root / "leaf.pem").write_bytes(leaf.public_bytes(pem))
    (root / "leaf.key").write_bytes(key.private_bytes(pem, serialization.PrivateFormat.PKCS8, serialization.NoEncryption()))
    return root / "ca.pem"


class Upstream:
    """Synthetic api.anthropic.com + bridge.claudeusercontent.com over TLS on 127.0.0.1:443."""

    def __init__(self, root):
        self.hits, self.frames = [], []
        self.root = root

    def start(self):
        import tornado.httpserver
        import tornado.ioloop
        import tornado.web
        import tornado.websocket

        up = self
        by_token = {token: slot for slot, token in TOKENS.items()}

        class Api(tornado.web.RequestHandler):
            def handle(self):
                auth = self.request.headers.get("Authorization", "")
                slot = by_token.get(auth.removeprefix("Bearer "))
                up.hits.append({"method": self.request.method, "path": self.request.uri, "slot": slot,
                                "auth": auth, "headers": dict(self.request.headers)})
                path = self.request.path
                if slot is None:
                    self.set_status(401)
                    return self.finish({"type": "error", "error": {"type": "authentication_error"}})
                alias = next(a for a, s in SLOTS.items() if s == slot)
                if path == "/api/oauth/profile":
                    return self.finish({"account": {"email": alias, "uuid": UUIDS[slot]},
                                        "organization": {"uuid": "00000000-0000-4000-8000-00000000000" + slot,
                                                         "organization_type": "claude_max", "rate_limit_tier": "t"}})
                if path == "/api/oauth/usage":
                    return self.finish({"five_hour": {"utilization": 1}, "seven_day": {"utilization": 2}})
                if path == "/api/frame/frames":
                    return self.finish({"frames": [{"slug": f"art-{slot}", "title": f"artifact of {alias}", "token": "x"}]})
                if path.startswith("/v1/code/sessions"):
                    return self.finish({"id": f"cse_{slot}"})
                self.set_status(404)
                self.finish({"type": "error", "error": {"type": "not_found_error"}})

            get = post = put = delete = patch = handle

        class Bridge(tornado.websocket.WebSocketHandler):
            def open(self, uuid):
                self.uuid, self.slot = uuid, None

            def on_message(self, raw):
                frame = json.loads(raw)
                up.frames.append((self.uuid, frame))
                if frame.get("type") == "connect":
                    slot = by_token.get(frame.get("oauth_token"))
                    if slot is None or UUIDS[slot] != self.uuid:
                        self.write_message(json.dumps({"type": "error"}))
                        return self.close()
                    self.slot = slot
                    self.write_message(json.dumps({"type": "paired"}))
                elif frame.get("type") == "list_extensions":
                    self.write_message(json.dumps({"type": "extensions_list", "extensions": [
                        {"deviceId": f"device-{self.slot}", "name": f"Chrome {self.slot}"}]}))
                elif frame.get("type") == "tool_call":
                    self.write_message(json.dumps({"type": "tool_result", "tool_use_id": frame["tool_use_id"],
                                                   "content": [{"type": "text", "text": f"ran on {frame['target_device_id']}"}]}))

        def serve():
            asyncio.set_event_loop(asyncio.new_event_loop())
            ctx = ssl.create_default_context(ssl.Purpose.CLIENT_AUTH)
            ctx.load_cert_chain(self.root / "leaf.pem", self.root / "leaf.key")
            app = tornado.web.Application([(r"/chrome/([0-9a-f-]{36})", Bridge), (r"/.*", Api)])
            server = tornado.httpserver.HTTPServer(app, ssl_options=ctx)
            server.listen(443, "127.0.0.1")
            self.server, self.loop = server, tornado.ioloop.IOLoop.current()
            self.ready.set()
            self.loop.start()
            server.stop()
            self.loop.close(all_fds=True)

        self.ready = threading.Event()
        self.thread = threading.Thread(target=serve, daemon=True)
        self.thread.start()
        assert self.ready.wait(5)

    def stop(self):
        self.loop.add_callback(self.loop.stop)
        self.thread.join(10)


def responses_sse(model, item):
    reply = {"id": "resp_stock", "object": "response", "model": model, "status": "completed", "output": [item],
             "usage": {"input_tokens": 5, "output_tokens": 3, "total_tokens": 8}}
    events = [{"type": "response.created", "response": {**reply, "status": "in_progress", "output": []}}]
    if item["type"] == "function_call":
        events += [{"type": "response.output_item.added", "output_index": 0, "item": {**item, "arguments": ""}},
                   {"type": "response.function_call_arguments.delta", "output_index": 0, "item_id": item["id"],
                    "delta": item["arguments"]},
                   {"type": "response.function_call_arguments.done", "output_index": 0, "item_id": item["id"],
                    "arguments": item["arguments"]}]
    else:
        events += [{"type": "response.output_item.added", "output_index": 0, "item": {**item, "content": []}},
                   {"type": "response.output_text.delta", "output_index": 0, "content_index": 0,
                    "delta": item["content"][0]["text"]}]
    events += [{"type": "response.output_item.done", "output_index": 0, "item": item},
               {"type": "response.completed", "response": reply}]
    return "".join(f"event: {e['type']}\ndata: {json.dumps(e)}\n\n" for e in events).encode()


class ModelUpstream:
    """Synthetic provider APIs behind the real stock CPA: Codex Responses (scripts tool calls by prompt keyword),
    Anthropic Messages (zai) and OpenAI chat (openrouter). Each path answers distinct text."""

    def __init__(self):
        self.hits = []

    def start(self):
        from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

        up = self

        class H(BaseHTTPRequestHandler):
            def log_message(self, *a):
                pass

            def reply(self, status, data, ctype="application/json"):
                data = data if isinstance(data, bytes) else json.dumps(data).encode()
                self.send_response(status)
                self.send_header("Content-Type", ctype)
                self.send_header("Content-Length", str(len(data)))
                self.end_headers()
                self.wfile.write(data)

            def do_POST(self):
                body = json.loads(self.rfile.read(int(self.headers.get("content-length", 0))) or b"{}")
                up.hits.append((self.path, {k.lower(): v for k, v in self.headers.items()}, body))
                route = self.path.split("?")[0]
                if route.endswith("/v1/messages"):
                    return self.reply(200, {"id": "msg_up", "type": "message", "role": "assistant", "model": body["model"],
                                            "content": [{"type": "text", "text": "messages-ok"}], "stop_reason": "end_turn",
                                            "usage": {"input_tokens": 5, "output_tokens": 1}})
                if route.endswith("/chat/completions"):
                    return self.reply(200, {"id": "c1", "object": "chat.completion", "model": body["model"],
                                            "choices": [{"index": 0, "finish_reason": "stop",
                                                         "message": {"role": "assistant", "content": "chat-ok"}}],
                                            "usage": {"prompt_tokens": 5, "completion_tokens": 1, "total_tokens": 6}})
                if not route.endswith("/responses"):
                    return self.reply(404, {"error": "mock: no route"})
                items = body.get("input", [])
                tools = {t.get("name") for t in body.get("tools", [])} | {
                    t.get("name") for i in items if i.get("type") == "additional_tools" for t in i.get("tools", [])}
                called = {i.get("name") for i in items if i.get("type") == "function_call"}
                text = json.dumps(items)
                item = {"type": "message", "id": "msg_up", "role": "assistant", "status": "completed",
                        "content": [{"type": "output_text", "text": "codex-ok", "annotations": []}]}
                for keyword, tool in (("CALL-ARTIFACTS", "mcp__account-artifacts__list_artifacts"),
                                      ("CALL-CHROME", "mcp__claude-in-chrome__list_connected_browsers")):
                    if keyword not in text or tool in called:
                        continue
                    if tool in tools:  # loaded (stock added it from the ToolSearch tool_reference): call it once
                        name, args = tool, {}
                    elif "ToolSearch" in tools and "ToolSearch" not in called:  # MCP tools are deferred
                        name, args = "ToolSearch", {"query": "select:" + tool, "max_results": 1}
                    else:
                        continue
                    item = {"type": "function_call", "id": "fc_" + name[-8:], "call_id": "call_" + name[-8:],
                            "name": name, "arguments": json.dumps(args), "status": "completed"}
                    break
                self.reply(200, responses_sse(body.get("model", ""), item), "text/event-stream")

        self.server = ThreadingHTTPServer(("127.0.0.1", MOCK_PORT), H)
        threading.Thread(target=self.server.serve_forever, daemon=True).start()


def start_stock_cpa(home, log):
    """The real stock binary via cc-stock-cpa, its provider rows pointed at ModelUpstream."""
    kd, op = server_test.keys_dir(home), server_test.operator_file(home, home / "isolated-auth")
    proc = subprocess.Popen([sys.executable, "-c", server_test.CHILD, str(SCRIPTS / "cc-stock-cpa"), "serve",
                             "--keys-dir", str(kd), "--config", str(op), "openrouter", "zai"],
                            env={"HOME": str(home), "PATH": os.environ["PATH"], "CPA_BIN": os.environ["CPA_BIN"]},
                            stdout=log, stderr=subprocess.STDOUT)
    for _ in range(100):
        assert proc.poll() is None, "stock CPA exited"
        if listening(CPA_PORT):
            return proc
        time.sleep(0.1)
    proc.terminate()
    raise AssertionError("stock CPA did not start")


def listening(port):
    try:
        socket.create_connection(("127.0.0.1", port), 0.2).close()
        return True
    except OSError:
        return False


@pytest.fixture
def stack(tmp_path):
    if not E2E:
        pytest.skip("set STOCK_FEATURES_E2E=1 inside the isolated namespace runner")
    if {name for _, name in socket.if_nameindex()} != {"lo"} or socket.gethostbyname("api.anthropic.com") != "127.0.0.1":
        pytest.skip("needs a loopback-only namespace whose /etc/hosts maps the Anthropic hosts to 127.0.0.1")
    if not os.environ.get("CPA_BIN"):
        pytest.skip("set CPA_BIN to the stock CLIProxyAPI v8.1.27 binary")
    home = tmp_path / "home"
    home.mkdir(mode=0o700)
    key = client_key(home)
    pylib, store = fake_cswap(tmp_path)
    ca = make_ca(tmp_path)
    upstream, llm = Upstream(tmp_path), ModelUpstream()
    upstream.start()
    llm.start()
    cpa_log = (tmp_path / "cpa.out").open("wb")
    cpa = start_stock_cpa(home, cpa_log)
    state = tmp_path / "serve"
    (state / "ca").mkdir(parents=True, mode=0o700)
    (state / "ca/config.yaml").write_text(f"ssl_verify_upstream_trusted_ca: {ca}\n")
    accounts = accounts_file(tmp_path / "serve-accounts.json")
    env = {"HOME": str(home), "PATH": os.environ["PATH"], "PYTHONPATH": str(pylib), "FAKE_CSWAP_ROOT": str(store),
           "SSL_CERT_FILE": str(ca), "TMPDIR": str(tmp_path)}
    log = (tmp_path / "router.out").open("w")
    proc = subprocess.Popen([sys.executable, str(SCRIPTS / "claude-account-router"), "--serve", "--stock-cpa",
                             "--state-dir", str(state), "--accounts-file", str(accounts), "--port", "18980",
                             "--api-port", "18981", "--router-bin", "/does-not-exist"], env=env, stdout=log, stderr=log)
    try:
        for _ in range(200):
            assert proc.poll() is None, (tmp_path / "router.out").read_text() + (state / "serve.log").read_text()
            if listening(18980) and listening(18981) and (state / "ca/mitmproxy-ca-cert.pem").exists():
                break
            time.sleep(0.1)
        else:
            raise AssertionError("stock account proxy did not start")
        proxy_ca = state / "ca/mitmproxy-ca-cert.pem"
        opener = urllib.request.build_opener(urllib.request.ProxyHandler({"https": "http://127.0.0.1:18980"}),
                                             urllib.request.HTTPSHandler(context=ssl.create_default_context(cafile=proxy_ca)))
        yield SimpleNamespace(tmp=tmp_path, home=home, env=env, upstream=upstream, llm=llm, opener=opener,
                              proxy_ca=proxy_ca, state=state, store=store, key=key)
    finally:
        proc.terminate()
        proc.wait(timeout=15)
        cpa.terminate()
        cpa.wait(timeout=15)
        upstream.stop()
        llm.server.shutdown()
        llm.server.server_close()
        log.close()
        cpa_log.close()
        assert not any(t in json.dumps(llm.hits) for t in (*TOKENS.values(), key, "proxy-account-")), "account material reached a provider"
        for f in tmp_path.rglob("*"):
            if f.is_file() and f.suffix in {".log", ".out", ".txt"}:
                assert not any(t in f.read_text(errors="replace") for t in TOKENS.values()), f"token leaked into {f}"


def fetch(opener, method, path, alias=None, body=None, auth=None):
    headers = {"Content-Type": "application/json", "anthropic-beta": "oauth-2025-04-20"}
    if alias or auth:
        headers["Authorization"] = auth or f"Bearer proxy-account-{alias}"
    data = json.dumps(body).encode() if body is not None else None
    try:
        with opener.open(urllib.request.Request("https://api.anthropic.com" + path, data, headers, method=method), timeout=10) as r:
            return r.status, r.read()
    except urllib.error.HTTPError as error:
        return error.code, error.read()


def test_e2e_account_endpoints_two_identities_over_connect_tls(stack):
    for alias in (MAIN, WORK):
        status, body = fetch(stack.opener, "GET", "/api/oauth/profile", alias)
        assert status == 200 and json.loads(body)["account"]["email"] == alias
        assert fetch(stack.opener, "GET", "/api/oauth/usage", alias)[0] == 200
        assert fetch(stack.opener, "GET", "/api/frame/frames?limit=5", alias + "+chrome=" + alias)[0] == 200
    assert [h["slot"] for h in stack.upstream.hits] == ["1", "1", "1", "2", "2", "2"]
    assert all(module.POOL_HEADER not in {k.lower() for k in h["headers"]} for h in stack.upstream.hits)
    assert fetch(stack.opener, "GET", "/api/oauth/profile", "nobody@example.com")[0] == 401
    assert len(stack.upstream.hits) == 6 and stack.llm.hits == []


def test_e2e_remote_control_owner_and_private(stack):
    assert fetch(stack.opener, "POST", "/v1/code/sessions", f"{WORK}+rc={MAIN}", {})[0] == 200
    assert stack.upstream.hits[-1]["slot"] == "1"
    status, _ = fetch(stack.opener, "POST", "/v1/code/sessions", f"{MAIN}+private", {})
    assert status == 401 and stack.upstream.hits[-1]["auth"] == ""  # Anthropic refuses: never mirrored


def test_e2e_inference_and_api_port_reach_only_the_stock_gateway(stack):
    body = {"model": "sol-medium-fast[1m]", "max_tokens": 8, "messages": [{"role": "user", "content": "hi"}]}
    status, reply = fetch(stack.opener, "POST", "/v1/messages?beta=true", WORK, body)
    assert status == 200 and json.loads(reply)["content"][0]["text"] == "codex-ok", reply
    path, headers, sent = stack.llm.hits[-1]
    assert path.startswith("/codex/") and headers["authorization"] == "Bearer " + server_test.KEYS["codex"]
    assert sent["model"] == "gpt-6.1-sol" and sent["reasoning"]["effort"] == "medium"
    reverse = urllib.request.build_opener(urllib.request.ProxyHandler({}))
    req = urllib.request.Request("http://127.0.0.1:18981/v1/messages", json.dumps(body).encode(),
                                 {"x-api-key": API_KEY, "content-type": "application/json"})
    with reverse.open(req, timeout=10) as r:
        assert r.status == 200 and json.loads(r.read())["content"][0]["text"] == "codex-ok"
    assert len(stack.llm.hits) == 2 and stack.upstream.hits == []


@pytest.mark.parametrize("model, route, answer", [("sol-high", "/codex/responses", "codex-ok"),
                                                  ("glm-5.4", "/zai/v1/messages", "messages-ok"),
                                                  ("openrouter/nvidia/nemotron-3.5-lightning:free",
                                                   "/openrouter/chat/completions", "chat-ok")])
def test_e2e_tool_search_history_through_each_stock_translator(stack, model, route, answer):
    """The client's ToolSearch result (tool_reference) reaches each stock translator; prior private history does not."""
    tool = "mcp__claude-in-chrome__list_connected_browsers"
    body = {"model": model, "max_tokens": 8,
            "tools": [{"name": "ToolSearch", "input_schema": {"type": "object"}},
                      {"name": tool, "defer_loading": True, "description": "d", "input_schema": {"type": "object"}}],
            "messages": [{"role": "user", "content": "CALL-NONE"},
                         {"role": "assistant", "content": [
                             {"type": "thinking", "thinking": "private-reasoning-canary", "signature": "cpa:opaque"},
                             {"type": "redacted_thinking", "data": "opaque-redacted-canary"},
                             {"type": "tool_use", "id": "toolu_1", "name": "ToolSearch", "input": {"query": "select:" + tool}}]},
                         {"role": "user", "content": [{"type": "tool_result", "tool_use_id": "toolu_1", "content": [
                             {"type": "tool_reference", "tool_name": tool}]}]}]}
    status, reply = fetch(stack.opener, "POST", "/v1/messages?beta=true", MAIN, body)
    assert status == 200 and json.loads(reply)["content"][0]["text"] == answer, reply
    path, _, sent = stack.llm.hits[-1]
    assert path.split("?")[0] == route and tool in json.dumps(sent)
    assert "canary" not in json.dumps(stack.llm.hits)
    if route.startswith("/codex/"):  # stock loads the referenced deferred tool natively
        assert any(t.get("name") == tool for i in sent["input"] if i.get("type") == "additional_tools" for t in i["tools"])


class TunnelSocket:
    """A native-protocol client: CONNECT through the account proxy, TLS with its CA, then wsproto."""

    def __init__(self, ca, path, port=18980):
        from wsproto import WSConnection
        from wsproto.connection import ConnectionType
        from wsproto.events import Request

        raw = socket.create_connection(("127.0.0.1", port), 10)
        raw.sendall(b"CONNECT bridge.claudeusercontent.com:443 HTTP/1.1\r\nHost: bridge.claudeusercontent.com:443\r\n\r\n")
        reply = b""
        while b"\r\n\r\n" not in reply:
            reply += raw.recv(4096)
        assert reply.split()[1] == b"200", reply
        self.sock = ssl.create_default_context(cafile=ca).wrap_socket(raw, server_hostname="bridge.claudeusercontent.com")
        self.ws, self.pending = WSConnection(ConnectionType.CLIENT), []
        self.sock.sendall(self.ws.send(Request(host="bridge.claudeusercontent.com", target=path)))
        from wsproto.events import AcceptConnection

        accepted = False
        while not accepted:
            self.ws.receive_data(self.sock.recv(65536))
            accepted = any(isinstance(e, AcceptConnection) for e in self.ws.events())

    def send(self, frame):
        from wsproto.events import TextMessage

        self.sock.sendall(self.ws.send(TextMessage(json.dumps(frame))))

    def recv(self):
        from wsproto.events import Ping, TextMessage

        while not self.pending:
            data = self.sock.recv(65536)
            assert data, "bridge closed"
            self.ws.receive_data(data)
            for event in self.ws.events():
                if isinstance(event, TextMessage):
                    self.pending.append(json.loads(event.data))
                elif isinstance(event, Ping):
                    self.sock.sendall(self.ws.send(event.response()))
        return self.pending.pop(0)

    def until(self, kind):
        while (frame := self.recv())["type"] != kind:
            pass
        return frame


def test_e2e_chrome_bridge_aggregates_both_identities(stack):
    ws = TunnelSocket(stack.proxy_ca, f"/chrome/{UUIDS['1']}")
    ws.send({"type": "connect", "client_type": "claude-code", "oauth_token": f"proxy-account-{MAIN}+chromes"})
    assert ws.recv()["type"] == "paired"
    ws.send({"type": "list_extensions"})
    rows = ws.until("extensions_list")["extensions"]
    # +chromes = every configured account; "disabled" only leaves the inference pool (legacy behaviour).
    assert len(rows) == 3 and len({r["deviceId"] for r in rows}) == 3
    assert not {r["deviceId"] for r in rows} & {"device-1", "device-2", "device-3"}  # exported ids, never native ones
    for row in rows:
        ws.send({"type": "tool_call", "tool_use_id": "t-" + row["deviceId"], "target_device_id": row["deviceId"],
                 "tool": "navigate", "args": {}})
        assert ws.until("tool_result")["content"][0]["text"] in {"ran on device-1", "ran on device-2", "ran on device-3"}
    ws.send({"type": "tool_call", "tool_use_id": "t-x", "target_device_id": "device-2", "tool": "navigate", "args": {}})
    refused = ws.until("tool_result")
    assert refused["is_error"] is True
    ws.sock.close()
    connects = [(uuid, f["oauth_token"]) for uuid, f in stack.upstream.frames if f["type"] == "connect"]
    assert sorted(connects) == sorted((UUIDS[s], TOKENS[s]) for s in "123")
    calls = [(uuid, f["target_device_id"]) for uuid, f in stack.upstream.frames if f["type"] == "tool_call"]
    assert sorted(calls) == [(UUIDS[s], "device-" + s) for s in "123"]


def test_e2e_chrome_account_selection_routes_only_to_selected(stack):
    ws = TunnelSocket(stack.proxy_ca, f"/chrome/{UUIDS['1']}")
    ws.send({"type": "connect", "client_type": "claude-code", "oauth_token": f"proxy-account-{MAIN}+chrome={WORK}"})
    assert ws.recv()["type"] == "paired"
    ws.send({"type": "list_extensions"})
    rows = ws.until("extensions_list")["extensions"]
    assert len(rows) == 1
    ws.send({"type": "tool_call", "tool_use_id": "t1", "target_device_id": rows[0]["deviceId"], "tool": "navigate", "args": {}})
    assert ws.until("tool_result")["content"][0]["text"] == "ran on device-2"
    ws.sock.close()


@pytest.mark.skipif(not os.environ.get("TEST_CLAUDE_BIN"), reason="set TEST_CLAUDE_BIN for the real client")
def test_e2e_real_client_feature_discovery_and_main_artifacts(stack):
    bindir = stack.tmp / "client-bin"
    bindir.mkdir()
    (bindir / "claude").symlink_to(Path(os.environ["TEST_CLAUDE_BIN"]).absolute())
    client_accounts = write_private(stack.tmp / "client-accounts.json", json.dumps({"accounts": {MAIN: 1, WORK: 2}, "main": MAIN}))
    env = {**stack.env, "PATH": f"{bindir}:{SCRIPTS}:{os.environ['PATH']}", "CC_PROXY_ACCOUNTS": str(client_accounts)}
    env.pop("PYTHONPATH"), env.pop("SSL_CERT_FILE")
    for name in ("UV_CACHE_DIR", "UV_PYTHON_INSTALL_DIR"):
        if os.environ.get(name):
            env[name] = os.environ[name]
    artifacts_python = os.environ.get("ARTIFACTS_PYTHON")
    if artifacts_python:
        # Offline uv cannot resolve the adapter's script deps; run the same adapter with a pre-built env instead.
        (bindir / "uv").write_text(f'#!/bin/sh\n[ "$1 $2" = "run --script" ] || exit 2\nshift 2\nexec {artifacts_python} "$@"\n')
        (bindir / "uv").chmod(0o755)
    base = [str(SCRIPTS / "claude-accounts"), "--state-dir", str(stack.tmp / "client"), "--via", "http://127.0.0.1:18980",
            "--via-ca", str(stack.proxy_ca), "--", "--model", "sol-high-fast", "--output-format", "stream-json", "--verbose",
            "--max-turns", "5", "--allowedTools", "ToolSearch,mcp__account-artifacts__list_artifacts,mcp__claude-in-chrome__list_connected_browsers"]
    results = {}
    for name, prompt in (("plain", "reply ok"), ("artifacts", "CALL-ARTIFACTS"), ("chrome", "CALL-CHROME")):
        done = subprocess.run([*base, "-p", prompt], env=env, cwd=stack.tmp, capture_output=True, text=True, timeout=90, check=False)
        events = [json.loads(line) for line in done.stdout.splitlines() if line.startswith("{")]
        results[name] = (done.returncode, events)
        (stack.tmp / f"client-{name}.json").write_text(json.dumps(events))
    report = {}
    init = next(e for e in results["plain"][1] if e.get("subtype") == "init")
    report["mcp_servers"] = {s["name"]: s["status"] for s in init.get("mcp_servers", [])}
    report["tools"] = sorted(t for t in init.get("tools", []) if t.startswith("mcp__") or "omputer" in t)
    for name in ("artifacts", "chrome"):
        tool_results = [b for e in results[name][1] if e.get("type") == "user"
                        for b in e["message"].get("content", []) if isinstance(b, dict) and b.get("type") == "tool_result"]
        report[name] = json.dumps(tool_results)[:600]
    report["upstream"] = [(h["method"], h["path"].split("?")[0], h["slot"]) for h in stack.upstream.hits]
    report["upstream_models"] = sorted({b.get("model") for _, _, b in stack.llm.hits})
    report["upstream_tools"] = sorted({t.get("name") for _, _, b in stack.llm.hits for t in [
        *b.get("tools", []), *(t for i in b.get("input", []) if i.get("type") == "additional_tools" for t in i["tools"])]
        if "mcp__" in str(t.get("name")) or t.get("name") == "ToolSearch"})
    report["bridge_connects"] = [(u, f.get("oauth_token") in TOKENS.values()) for u, f in stack.upstream.frames if f["type"] == "connect"]
    report["upstream_requests"] = [(path, b.get("model"), len(b.get("tools", [])), json.dumps(b.get("input"))[-300:])
                                   for path, _, b in stack.llm.hits]
    out = os.environ.get("STOCK_FEATURES_REPORT")
    if out:
        Path(out).write_text(json.dumps(report, indent=1))
    assert results["plain"][0] == 0 and results["plain"][1][-1]["result"] == "codex-ok"
    assert {("GET", "/api/oauth/profile", "1"), ("GET", "/api/oauth/profile", "2")} <= set(report["upstream"])
    assert report["upstream_models"] == ["gpt-6.1-sol"]
    assert ("GET", "/api/frame/frames", "1") in report["upstream"], report["artifacts"]
    assert "artifact of main@example.com" in report["artifacts"] and "work@example.com" not in report["artifacts"]
    assert all(slot != "2" for _, path, slot in report["upstream"] if path.startswith("/api/frame"))
    assert "device-2" in report["chrome"] and sorted(report["bridge_connects"]) == [(UUIDS[s], True) for s in "123"]


def test_stock_model_list_limits_and_credentials(stock):
    url = 'https://api.anthropic.com/v1/models?limit=1'
    r = run(stock.inject, flow_for('GET', url)).response
    listing = json.loads(r.content)
    assert len(listing['data']) == 1 and listing['has_more']
    assert listing['first_id'] == listing['last_id'] == listing['data'][0]['id']
    assert run(stock.inject, flow_for('GET', url, 'Bearer proxy-account-unknown')).response.status_code == 401
    assert run(stock.inject, flow_for('GET', url + 'x')).response.status_code == 400


@pytest.mark.parametrize('path', sorted(module.MODEL_PATHS))
def test_stock_forced_model(stock, path):
    stock.inject.session_models['s1'] = 'sol[1m]'
    flow = run(stock.inject, inference(path=path, model='glm-5.4'))
    assert json.loads(flow.request.content)['model'] == 'gpt-6.1-sol'
    assert module.SESSION_MODEL_HEADER not in flow.request.headers
    stock.inject.session_models['s1'] = 'unavailable'
    assert run(stock.inject, inference(path=path)).response.status_code == 400


def test_stock_request_limit(stock):
    flow = inference()
    flow.request.headers['content-length'] = str(64 * 1024 * 1024 + 1)
    assert run(stock.inject, flow).response.status_code == 413


def test_loopback_pilot_keeps_feature_placeholders_off_inference(stock):
    inject = stock.inject
    inject.upstream = module.server_spec.parse('http://127.0.0.1:18980', 'http')
    for path in ('/api/oauth/profile', '/api/frame/frames?limit=1'):
        auth = f'Bearer proxy-account-{MAIN}+chromes'
        feature = run(inject, flow_for('GET', 'https://api.anthropic.com' + path, auth))
        assert feature.server_conn.via == inject.upstream
        assert feature.request.headers['authorization'] == auth
    chat = run(inject, inference())
    assert chat.request.port == CPA_PORT and not chat.server_conn.via
    assert chat.request.headers['authorization'] == 'Bearer ' + stock.key
    assert not stock.fetched


def test_e2e_loopback_pilot(stack):
    state = stack.tmp / 'pilot'
    config = accounts_file(stack.tmp / 'pilot-accounts.json')
    env = {'HOME': str(stack.home), 'PATH': os.environ['PATH'], 'TMPDIR': str(stack.tmp)}
    with (stack.tmp / 'pilot.out').open('wb') as log:
        proc = subprocess.Popen([sys.executable, str(SCRIPTS / 'claude-account-router'), '--serve', '--stock-cpa',
                                 '--state-dir', str(state), '--accounts-file', str(config), '--port', '18984',
                                 '--via', 'http://127.0.0.1:18980', '--via-ca', str(stack.proxy_ca),
                                 '--router-bin', '/does-not-exist'], env=env, stdout=log, stderr=log)
        try:
            ca = state / 'ca/mitmproxy-ca-cert.pem'
            for _ in range(150):
                assert proc.poll() is None, (stack.tmp / 'pilot.out').read_text()
                if ca.exists() and listening(18984):
                    break
                time.sleep(.1)
            opener = urllib.request.build_opener(urllib.request.ProxyHandler({'https': 'http://127.0.0.1:18984'}),
                                                 urllib.request.HTTPSHandler(context=ssl.create_default_context(cafile=ca)))
            for path in ('/api/oauth/profile', '/api/frame/frames?limit=1'):
                assert fetch(opener, 'GET', path, MAIN)[0] == 200
            assert [h['slot'] for h in stack.upstream.hits] == ['1', '1']
            ws = TunnelSocket(ca, f"/chrome/{UUIDS['1']}", port=18984)
            try:
                ws.send({'type': 'connect', 'client_type': 'claude-code', 'oauth_token': f'proxy-account-{MAIN}+chromes'})
                assert ws.recv()['type'] == 'paired'
                ws.send({'type': 'list_extensions'})
                assert len(ws.until('extensions_list')['extensions']) == 3
            finally:
                ws.sock.close()
            body = {'model': 'sol', 'max_tokens': 32, 'messages': [{'role': 'user', 'content': 'hi'}]}
            assert fetch(opener, 'POST', '/v1/messages', MAIN, body)[0] == 200
            assert len(stack.llm.hits) == 1 and len(stack.upstream.hits) == 2
        finally:
            proc.terminate()
            proc.wait(timeout=15)
