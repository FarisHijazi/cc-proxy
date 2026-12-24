"""cc-stock-cpa: private config-only start of an unmodified CLIProxyAPI v8.1.27.

Unit tests always run. The integration test needs CPA_BIN (the stock binary) and a loopback-only network namespace:
    unshare -Urn sh -c 'ip link set lo up; CPA_BIN=... python3 -m pytest tests/stock_cpa_server_test.py'
Set USAGE_PLUGIN to the pinned usage-statistics.so to also cover --stats and the usage command.
"""

import json
import os
import re
import runpy
import socket
import ssl
import subprocess
import sys
import threading
import time
import urllib.error
import urllib.request
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path

import pytest

SCRIPT = Path(__file__).parents[1] / "scripts/cc-stock-cpa"
URL = "http://127.0.0.1:18978"
MOCK_PORT = 18979
KEYS = {
    "openrouter": "synthetic-or-key-AAAA1111",
    "zai": "synthetic-zai-key-BBBB2222",
    "custom": "synthetic-custom-key-CCCC3333",
    "codex": "synthetic-codex-key-DDDD4444",
}
MGMT = "synthetic-mgmt-secret-EEEE5555"


def load(home, monkeypatch):
    monkeypatch.setenv("HOME", str(home))
    return runpy.run_path(str(SCRIPT), run_name="cc_stock_cpa")


def private_file(path, text):
    path.parent.mkdir(mode=0o700, parents=True, exist_ok=True)
    path.write_text(text)
    path.chmod(0o600)
    return path


def keys_dir(home):
    d = home / "keys"
    for name in ("openrouter", "zai"):
        private_file(d / name, KEYS[name] + "\n")
    d.chmod(0o700)
    return d


def operator_file(home, auth_dir, upstream=f"http://127.0.0.1:{MOCK_PORT}"):
    config = {
        "host": "0.0.0.0", "port": 9999, "debug": True, "request-log": True, "ws-auth": False,
        "remote-management": {"allow-remote": True, "secret-key": MGMT},
        "pprof": {"enable": True, "addr": "127.0.0.1:8316"},
        "auth-dir": str(auth_dir),
        "api-keys": {
            "openai-compatibility": [{
                "name": "custom", "prefix": "custom", "base-url": f"{upstream}/custom",
                "models": [{"name": "m1", "alias": "m1"}, {"name": "x/quota429", "alias": "x/quota429"}],
                "keys": [{"api-key": KEYS["custom"]}],
            }],
            "codex": [{
                "name": "codex-1", "base-url": f"{upstream}/codex",
                "models": [{"name": m, "alias": m} for m in ("gpt-5.5", "gpt-6-sol", "gpt-6.1-sol")],
                "keys": [{"api-key": KEYS["codex"]}],
            }],
        },
    }
    auth_dir.mkdir(mode=0o700, parents=True, exist_ok=True)
    return private_file(home / "operator.json", json.dumps(config))


def test_keyed_providers_are_off_without_an_explicit_directory(tmp_path, monkeypatch):
    m = load(tmp_path, monkeypatch)
    with pytest.raises(SystemExit, match="keys-dir"):
        m["configuration"](["zai"], None, None, "c" * 40, False)


def test_operator_config_cannot_reopen_owned_settings(tmp_path, monkeypatch, capsys):
    m = load(tmp_path, monkeypatch)
    m["STATE"].mkdir(parents=True, mode=0o700)
    c = m["configuration"](["openrouter", "zai"], keys_dir(tmp_path),
                           operator_file(tmp_path, tmp_path / "auth"), "c" * 40, False)
    assert c["server"]["host"] == "127.0.0.1" and c["server"]["port"] == 18978 and c["server"]["commercial-mode"]
    assert c["access"] == {"api-keys": ["c" * 40]}
    assert c["management"]["secret-key"] == "" and not c["management"]["allow-remote"]
    assert c["plugins"] == {"enabled": False} and not c["observability"]["pprof"]["enable"]
    assert not {"host", "port", "debug", "request-log", "ws-auth", "remote-management", "pprof", "auth-dir"} & c.keys()
    assert c["oauth"]["auth-dir"] == str(tmp_path / "auth")
    assert c["oauth"]["providers"]["aistudio"]["ws-auth"] is True
    assert c["oauth"]["providers"]["antigravity"]["antigravity-credits"] is False
    assert [g["name"] for g in c["api-keys"]["openai-compatibility"]] == ["custom", "openrouter"]
    assert [g["name"] for g in c["api-keys"]["claude"]] == ["zai"] and c["api-keys"]["codex"][0]["name"] == "codex-1"
    err = capsys.readouterr().err
    assert "remote-management" in err and MGMT not in err


@pytest.mark.parametrize("problem", [None, "extra", "library", "rules", "shadow", "symlink", "mode"])
def test_fallback_requires_exact_private_release(tmp_path, monkeypatch, problem):
    import hashlib

    m = load(tmp_path, monkeypatch)
    config = m["configuration"]
    folder = m["STATE"] / "fallback"
    lib = private_file(folder / "model-fallback-router.so", "test binary")
    rules = private_file(m["STATE"] / "fallback.json", '{"execution_transform":{"enabled":false}}')
    for key, path in [("FALLBACK_SHA256", lib), ("RULES_SHA256", rules)]:
        monkeypatch.setitem(config.__globals__, key, hashlib.sha256(path.read_bytes()).hexdigest())
    if problem == "extra":
        private_file(folder / "extra.so", "unknown")
    elif problem == "library":
        lib.write_text("different")
    elif problem == "rules":
        rules.write_text('{}')
    elif problem == "shadow":
        (folder / ".shadow").symlink_to(tmp_path)
    elif problem == "symlink":
        rules.symlink_to(rules.rename(tmp_path / "other.json"))
    elif problem == "mode":
        lib.chmod(0o644)
    if problem:
        with pytest.raises(SystemExit):
            config([], None, None, "c" * 40, False, True)
    else:
        assert config([], None, None, "c" * 40, False, True)["plugins"] == {
            "enabled": True, "dir": str(folder), "configs": {"model-fallback-router": json.loads(rules.read_bytes())}
        }


def test_legacy_client_keys_dropped_and_legacy_rows_conflict(tmp_path, monkeypatch):
    m = load(tmp_path, monkeypatch)
    legacy = private_file(tmp_path / "legacy.json", json.dumps({"api-keys": ["old-client"], "openai-compatibility": []}))
    c = m["configuration"]([], None, legacy, "c" * 40, False)
    assert c["access"]["api-keys"] == ["c" * 40] and c["api-keys"] == {}
    with pytest.raises(SystemExit, match="legacy 'openai-compatibility'"):
        m["configuration"](["openrouter"], keys_dir(tmp_path), legacy, "c" * 40, False)


@pytest.mark.parametrize("problem", ["mode", "relative-auth", "yaml"])
def test_operator_config_must_be_private_json_with_absolute_auth_dir(tmp_path, monkeypatch, problem):
    m = load(tmp_path, monkeypatch)
    path = operator_file(tmp_path, tmp_path / "auth")
    if problem == "mode":
        path.chmod(0o644)
    elif problem == "relative-auth":
        path.write_text(json.dumps({"auth-dir": "~/.cli-proxy-api"}))
    else:
        path.write_text("host: 0.0.0.0\n")
    with pytest.raises(SystemExit):
        m["configuration"]([], None, path, "c" * 40, False)


def test_client_key_is_created_once_and_private(tmp_path, monkeypatch):
    m = load(tmp_path, monkeypatch)
    m["STATE"].mkdir(parents=True, mode=0o700)
    first = m["client_key"]()
    assert first == m["client_key"]() and len(first) >= 32
    path = tmp_path / ".local/state/cc-stock-cpa/client"
    assert path.stat().st_mode & 0o777 == 0o600
    path.chmod(0o644)
    with pytest.raises(SystemExit):
        m["client_key"]()


# ---- integration against the real, unmodified binary ----

HITS = []


class Upstream(BaseHTTPRequestHandler):
    def log_message(self, *args):
        pass

    def reply(self, status, body, ctype="application/json"):
        data = body.encode() if isinstance(body, str) else json.dumps(body).encode()
        self.send_response(status)
        self.send_header("Content-Type", ctype)
        self.send_header("Content-Length", str(len(data)))
        self.end_headers()
        self.wfile.write(data)

    def do_POST(self):
        body = json.loads(self.rfile.read(int(self.headers.get("content-length", 0))) or b"{}")
        HITS.append((self.path, {k.lower(): v for k, v in self.headers.items()}, body))
        model, route = body.get("model", ""), self.path.split("?")[0]
        if "quota429" in model:
            return self.reply(429, {"error": {"message": "synthetic limit", "code": 429}})
        if route.endswith("/responses"):
            output = {"type": "message", "id": "msg_test", "role": "assistant", "status": "completed",
                      "content": [{"type": "output_text", "text": "ok", "annotations": []}]}
            reply = {"id": "resp_test", "object": "response", "model": model, "status": "completed",
                     "output": [output], "usage": {"input_tokens": 3, "output_tokens": 1, "total_tokens": 4}}
            events = [{"type": "response.created", "response": {**reply, "status": "in_progress", "output": []}},
                      {"type": "response.output_item.added", "output_index": 0, "item": {**output, "content": []}},
                      {"type": "response.output_text.delta", "output_index": 0, "content_index": 0, "delta": "ok"},
                      {"type": "response.output_item.done", "output_index": 0, "item": output},
                      {"type": "response.completed", "response": reply}]
            return self.reply(200, "".join(f"event: {e['type']}\ndata: {json.dumps(e)}\n\n" for e in events),
                              "text/event-stream")
        if route.endswith("/v1/messages"):
            return self.reply(200, {"id": "msg_mock", "type": "message", "role": "assistant", "model": model,
                                    "content": [{"type": "text", "text": "messages-ok"}], "stop_reason": "end_turn",
                                    "usage": {"input_tokens": 12, "output_tokens": 3}})
        if route.endswith("/chat/completions"):
            return self.reply(200, {"id": "c1", "object": "chat.completion", "model": model,
                                    "choices": [{"index": 0, "finish_reason": "stop",
                                                 "message": {"role": "assistant", "content": "chat-ok"}}],
                                    "usage": {"prompt_tokens": 11, "completion_tokens": 2, "total_tokens": 13}})
        return self.reply(404, {"error": "mock: no route"})


DIRECT = urllib.request.build_opener(urllib.request.ProxyHandler({}))


def call(path, key=None, body=None, headers=()):
    h = dict(headers)
    if key:
        h["Authorization"] = "Bearer " + key
    data = None
    if body is not None:
        data, h["Content-Type"] = json.dumps(body).encode(), "application/json"
    try:
        with DIRECT.open(urllib.request.Request(URL + path, data=data, headers=h), timeout=15) as r:
            return r.status, r.read().decode()
    except urllib.error.HTTPError as exc:
        return exc.code, exc.read().decode()


def listeners():
    found = set()
    for table in ("/proc/net/tcp", "/proc/net/tcp6"):
        for line in Path(table).read_text().splitlines()[1:]:
            local, state = line.split()[1], line.split()[3]
            if state == "0A":
                addr, port = local.split(":")
                found.add((addr, int(port, 16)))
    return found


CHILD = f"""
import runpy, sys
g = runpy.run_path(sys.argv[1], run_name="cc_stock_cpa")
for table in (g["CHAT"], g["MESSAGES"]):
    for name, (_, ids) in list(table.items()):
        table[name] = (f"http://127.0.0.1:{MOCK_PORT}/{{name}}", ids)
g["main"](sys.argv[2:])
"""


def masked(secret):
    return secret[:4] + "..." + secret[-4:]


@pytest.mark.skipif(not os.environ.get("CPA_BIN"), reason="set CPA_BIN to the stock CLIProxyAPI v8.1.27 binary")
def test_stock_binary_serves_private_config(tmp_path):
    if {name for _, name in socket.if_nameindex()} != {"lo"}:
        pytest.skip("run inside a loopback-only network namespace (unshare -Urn)")
    home = tmp_path / "home"
    home.mkdir(mode=0o700)
    state = home / ".local/state/cc-stock-cpa"
    kd, op = keys_dir(home), operator_file(home, home / "isolated-auth")
    env = {"HOME": str(home), "PATH": os.environ["PATH"], "CPA_BIN": os.environ["CPA_BIN"]}
    stats = os.environ.get("USAGE_PLUGIN")
    if stats:
        (state / "plugins").mkdir(parents=True, mode=0o700)
        (state / "plugins/usage-statistics.so").write_bytes(Path(stats).read_bytes())
    serve = [sys.executable, "-c", CHILD, str(SCRIPT), "serve", "--keys-dir", str(kd), "--config", str(op),
             *(["--stats"] if stats else []), "openrouter", "zai"]
    log = tmp_path / "server-output.txt"
    http = ThreadingHTTPServer(("127.0.0.1", MOCK_PORT), Upstream)
    threading.Thread(target=http.serve_forever, daemon=True).start()

    def start():
        p = subprocess.Popen(serve, env=env, stdout=log.open("ab"), stderr=subprocess.STDOUT)
        for _ in range(100):
            assert p.poll() is None, log.read_text()
            try:
                DIRECT.open(URL + "/healthz", timeout=1).close()
                return p
            except OSError:
                time.sleep(0.1)
        p.terminate()
        raise AssertionError("stock server did not start")

    def stop(p):
        p.terminate()
        p.wait(timeout=10)

    try:
        p = start()
        try:
            client = (state / "client").read_text()
            assert (state / "client").stat().st_mode & 0o777 == 0o600
            assert (state / "config.yaml").stat().st_mode & 0o777 == 0o400
            assert call("/v1/models")[0] == 401 and call("/v1/models", "old-client")[0] == 401
            status, text = call("/v1/models", client)
            ids = {m["id"] for m in json.loads(text)["data"]}
            assert status == 200 and {"openrouter/nvidia/nemotron-3.5-lightning:free", "glm-5.4", "custom/m1", "gpt-5.5"} <= ids

            assert call("/v1/chat/completions", client, {"model": "custom/m1",
                        "messages": [{"role": "user", "content": "hi"}]}) [0] == 200
            assert call("/v1/messages", client, {"model": "glm-5.4", "max_tokens": 16,
                        "messages": [{"role": "user", "content": "hi"}]}, {"anthropic-version": "2023-06-01"})[0] == 200
            assert call("/v1/messages", client, {"model": "openrouter/nvidia/nemotron-3.5-lightning:free", "max_tokens": 16,
                        "messages": [{"role": "user", "content": "hi"}]}, {"anthropic-version": "2023-06-01"})[0] == 200
            call("/v1/chat/completions", client, {"model": "gpt-5.5", "messages": [{"role": "user", "content": "hi"}]})
            assert call("/v1/chat/completions", client, {"model": "custom/x/quota429",
                        "messages": [{"role": "user", "content": "hi"}]})[0] == 429
            paths = {path.split("?")[0]: h for path, h, _ in HITS}
            assert paths["/custom/chat/completions"]["authorization"] == "Bearer " + KEYS["custom"]
            assert KEYS["zai"] in (paths["/zai/v1/messages"].get("x-api-key"), paths["/zai/v1/messages"].get("authorization", "")[7:])
            assert paths["/openrouter/chat/completions"]["authorization"] == "Bearer " + KEYS["openrouter"]
            assert any(path.startswith("/codex/") and KEYS["codex"] in str(h) for path, h, _ in HITS)
            assert client not in str(HITS)

            assert call("/v0/management/config", MGMT)[0] == 404 and call("/v8/management/config", MGMT)[0] == 404
            assert call("/management.html")[0] == 404
            assert call("/v1/ws", headers={"Connection": "Upgrade", "Upgrade": "websocket"})[0] == 401
            assert listeners() == {("0100007F", 18978), ("0100007F", MOCK_PORT)}

            if os.environ.get("TEST_ACCOUNTS_CPA"):
                through_accounts(home, env, client)
            dup = subprocess.run(serve, env=env, capture_output=True, text=True, timeout=10, check=False)
            assert dup.returncode != 0 and "already running" in dup.stderr
        finally:
            stop(p)
        p = start()
        try:
            assert (state / "client").read_text() == client and call("/v1/models", client)[0] == 200
        finally:
            stop(p)
    finally:
        http.shutdown()
        http.server_close()

    secrets_ = [*KEYS.values(), MGMT, client]
    output = log.read_text(errors="replace")
    assert "upstream execution failed" in output and "[redacted]" in output
    for s in secrets_:
        assert s not in output and masked(s) not in output, "server output leaked a credential"
    owned = {state / "config.yaml", state / "client", op, kd / "openrouter", kd / "zai"}
    for f in home.rglob("*"):
        if f.is_file() and f not in owned and not f.is_relative_to(state / "plugins") and not f.is_relative_to(state / "usage"):
            text = f.read_bytes().decode(errors="replace")
            assert not any(s in text or masked(s) in text for s in secrets_), f"credential persisted in {f}"
    assert not list(state.rglob("*.log")), "request or error logs were persisted"
    if stats:
        usage = subprocess.run([sys.executable, str(SCRIPT), "usage"], env=env, capture_output=True, text=True, timeout=10, check=False)
        assert usage.returncode == 0 and re.search(r"glm-5\.4\t1\t0\t12\t3", usage.stdout), usage.stdout


def through_accounts(home, env, client):
    """Real CONNECT/TLS proxy and stock CPA. There is no Rust/Go binary or login store."""
    config = private_file(home / "accounts-test.json", json.dumps({"accounts": {"work": 1}, "main": "work"}))
    state = home / "proxy"
    proxy = "http://127.0.0.1:18980"
    cmd = [sys.executable, str(SCRIPT.with_name("claude-account-router")), "--serve", "--stock-cpa",
           "--state-dir", str(state), "--accounts-file", str(config), "--port", "18980",
           "--router-bin", "/does-not-exist"]
    proc = subprocess.Popen(cmd, env=env)
    try:
        ca = state / "ca/mitmproxy-ca-cert.pem"
        for _ in range(150):
            assert proc.poll() is None
            if ca.exists() and ("0100007F", 18980) in listeners():
                break
            time.sleep(0.1)
        opener = urllib.request.build_opener(urllib.request.ProxyHandler({"https": proxy}),
                                              urllib.request.HTTPSHandler(context=ssl.create_default_context(cafile=ca)))
        origin = "https://api.anthropic.com"
        with opener.open(origin + "/v1/models", timeout=8) as reply:
            ids = {m["id"] for m in json.load(reply)["data"]}
        assert {"sol", "sol-fast", "gpt-6-sol", "glm-5.4"} <= ids

        with opener.open(origin + "/healthz", timeout=8) as reply:
            assert json.load(reply) == {"ok": True}
        for path in ("/v1/responses", "/v1/chat/completions", "/v1/images/generations", "/v1/images/edits",
                     "/v1/audio/transcriptions", "/monitor"):
            with pytest.raises(urllib.error.HTTPError) as denied:
                opener.open(urllib.request.Request(origin + path, b"{}", {"Authorization": "Bearer proxy-account-work"}), timeout=8)
            assert denied.value.code == 404

        def send(model, alias="work", **extra):
            headers = {"Content-Type": "application/json", "Authorization": "Bearer proxy-account-" + alias,
                       "X-Claude-Codex-Account-Pool": "private-canary", "Cookie": "private-canary",
                       "X-Claude-Codex-Fallback": "private-canary", "X-Claude-Codex-Session-Model": "private-canary"}
            data = json.dumps({"model": model, "stream": True, "max_tokens": 100,
                               "messages": [{"role": "user", "content": "hi"}],
                               "metadata": {"user_id": "private-canary"}, **extra}).encode()
            req = urllib.request.Request(origin + "/v1/messages?beta=true", data, headers)
            try:
                with opener.open(req, timeout=10) as reply:
                    assert b"message_stop" in reply.read()
                    return reply.status
            except urllib.error.HTTPError as error:
                return error.code

        for level in ("medium", "high", "xhigh"):
            for fast in (False, True):
                assert send(f"sol-{level}" + ("-fast" if fast else "") + "[1m]") == 200
                path, _, doc = HITS[-1]
                assert path.startswith("/codex/") and doc["model"] == "gpt-6.1-sol"
                assert doc["reasoning"]["effort"] == level
                assert (doc.get("service_tier") == "priority") == fast
        assert send("gpt-6-sol", speed="fast", output_config={"effort": "high"}) == 200
        doc = HITS[-1][2]
        assert doc["model"] == "gpt-6-sol" and doc["reasoning"]["effort"] == "high"
        assert doc["service_tier"] == "priority"
        assert send("sol-xhigh-ultrafast", speed="fast") == 200
        assert HITS[-1][2]["service_tier"] == "ultrafast"
        assert send("sol-medium-fast", output_config={"effort": "high"}, messages=[
            {"role": "assistant", "content": [{"type": "thinking", "thinking": "private-canary"},
                                               {"type": "text", "text": "previous-answer"}]},
            {"role": "user", "content": "continue"}]) == 200
        assert "previous-answer" in str(HITS[-1][2]) and HITS[-1][2]["reasoning"]["effort"] == "medium"
        added = {"type": "tool_addition", "tool": {"type": "tool_definition", "definition": {
            "name": "synthetic_lookup", "description": "Synthetic", "input_schema": {
                "type": "object", "properties": {"q": {"type": "string"}}}}}}
        midway = [{"role": "user", "content": "hi"}, {"role": "system", "content": [added]},
                  {"role": "user", "content": "use it"}]
        assert send("sol-medium", messages=midway) == 200
        tools = [t for item in HITS[-1][2]["input"] if item.get("type") == "additional_tools" for t in item["tools"]]
        assert [t["name"] for t in tools] == ["synthetic_lookup"] and tools[0]["parameters"]["properties"] == {"q": {"type": "string"}}
        assert not any(v in str(HITS) for v in (client, "proxy-account-", "private-canary"))
        count = len(HITS)
        assert send("sol", alias="unknown") == 401
        assert send("sol", thread={"type": "continue"}) == 400
        assert send("gpt-99-sol-xhigh-fast") == 400
        assert send("sol", messages=[{"role": "user", "content": [{"type": "document"}]}]) == 400
        assert send("glm-5.4", messages=midway) == 400
        assert send("sol", messages=[{"role": "user", "content": [added]}]) == 400
        reference = {"type": "tool_addition", "tool": {"type": "tool_reference", "name": "synthetic_lookup"}}
        assert send("sol", messages=[{"role": "system", "content": [reference]}, {"role": "user", "content": "hi"}]) == 400
        assert len(HITS) == count
        counter = urllib.request.Request(origin + "/v1/messages/count_tokens", json.dumps({
            "model": "sol-xhigh-fast", "messages": [{"role": "user", "content": "hi"}]}).encode(),
            {"Authorization": "Bearer proxy-account-work", "Content-Type": "application/json"})
        with opener.open(counter, timeout=10) as reply:
            assert json.load(reply)["input_tokens"] > 0
        if os.environ.get("TEST_CLAUDE_BIN"):
            real_client(home, env, config, ca, proxy)
    finally:
        proc.terminate()
        proc.wait(timeout=12)


def real_client(home, env, config, ca, proxy):
    state = home.parent / "client-state"
    cli = Path(os.environ["TEST_CLAUDE_BIN"]).absolute()
    local = home.parent / "client-bin"
    local.mkdir()
    (local / "claude").symlink_to(cli)
    profile = {"account": {"email": "user@example.com", "uuid": "11111111-1111-4111-8111-111111111111"},
               "organization": {"uuid": "22222222-2222-4222-8222-222222222222", "organization_type": "claude_max"}}
    private_file(state / "accounts/work/profiles.json", json.dumps({"work": {"at": time.time(), "profile": profile}}))
    env = {**env, "PATH": f"{local}:{SCRIPT.parent}:" + env["PATH"], "CC_PROXY_ACCOUNTS": str(config),
           "TMPDIR": str(home.parent)}
    command = [str(SCRIPT.with_name("claude-accounts")), "--state-dir", str(state), "--via", proxy,
               "--via-ca", str(ca), "--", "--no-chrome", "--strict-mcp-config", "--tools", "",
               "--output-format", "json", "--max-turns", "1"]
    for level, native in [("medium", False), ("high", False), ("xhigh", False), ("medium", True)]:
        start = len(HITS)
        selection = ["sol-fast", "--effort", level] if native else [f"sol-{level}-fast"]
        argv = [*command, "--model", *selection, "-p", "reply with ok"]
        result = subprocess.run(argv, env=env, cwd=home.parent, capture_output=True, text=True, timeout=25, check=False)
        assert result.returncode == 0, f"Claude Code exited {result.returncode} after {len(HITS)-start} calls"
        assert json.loads(result.stdout)["result"] == "ok"
        turns = [b for path, _, b in HITS[start:] if path.startswith("/codex/")]
        assert turns and turns[-1]["model"] == "gpt-6.1-sol"
        assert turns[-1]["reasoning"]["effort"] == level
        assert turns[-1]["service_tier"] == "priority"
        assert not any(v in str(HITS[start:]) for v in ("proxy-account-", "x-claude-codex-account-pool"))


def test_startup_waits_for_oauth_catalog(monkeypatch):
    catalog = runpy.run_path(str(SCRIPT.with_name("account_cpa.py")))["catalog"]
    replies = iter([[], ["claude-haiku-5-5"]])
    monkeypatch.setitem(catalog.__globals__, "_catalog_once", lambda: next(replies))
    assert catalog() == ["claude-haiku-5-5"]


def test_a_gemini_route_to_cursor_is_refused_and_the_rest_stays(tmp_path, monkeypatch, capsys):
    path = tmp_path / "operator.json"
    grok, agy = {"name": "cursor:grok-4.7", "alias": "grok"}, {"name": "agy-api:gemini-4-neon-high", "alias": "gemini-4-neon"}
    path.write_text(json.dumps({"api-keys": {"claude": [
        {"name": "cursor", "models": [{"name": "cursor:gemini-4-neon", "alias": "gemini-4-neon"}, grok, agy]}]}}))
    path.chmod(0o600)
    config = load(tmp_path, monkeypatch)["operator_config"](path)
    assert config["api-keys"]["claude"][0]["models"] == [grok, agy]
    assert "Refusing Gemini routes to Cursor: gemini-4-neon" in capsys.readouterr().err
