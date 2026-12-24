"""Run with uvx pytest tests/account_router_test.py (mitmdump required)."""

import json
import re
import runpy
import shutil
import signal
import socket
import subprocess
import sys
import threading
import time
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path

import pytest

launcher = runpy.run_path(
    str(Path(__file__).parents[1] / "scripts/claude-account-router")
)


@pytest.mark.parametrize("mode", ["serve", "via"])
def test_server_state_survives_main_account_changes(tmp_path, monkeypatch, mode):
    monkeypatch.delenv("TCC_PRIVATE", raising=False)
    names = launcher["main"].__globals__
    state = tmp_path / "state"
    accounts = tmp_path / "accounts.json"
    seen = []

    def capture(args, *values):
        seen.append(values[0] if mode == "serve" else values[2])
        return 0

    monkeypatch.setitem(names, mode, capture)
    for alias in ("work", "client-a"):
        accounts.write_text(json.dumps({"main": alias, "accounts": {alias: 1}}))
        monkeypatch.setattr(names["sys"], "argv", [
            "claude-account-router", "--accounts-file", str(accounts),
            "--state-dir", str(state),
            *(["--serve"] if mode == "serve" else ["--via", "http://127.0.0.1:18790"]),
        ])
        assert launcher["main"]() == 0

    assert seen == ([state, state] if mode == "serve" else [
        state / "accounts" / "work", state / "accounts" / "client-a",
    ])


def test_routing_boundary_and_loopback_only(tmp_path):
    command = launcher["proxy_command"]("http://127.0.0.1:18765", 19999, tmp_path)
    delimiter, method, pattern, replacement = command[-1].split("@")
    assert delimiter == "" and method == "~m POST"
    for suffix in (
        "/v1/messages",
        "/v1/messages?beta=true",
        "/v1/messages/count_tokens",
    ):
        assert (
            re.sub(pattern, replacement, "https://api.anthropic.com" + suffix)
            == replacement + suffix
        )
    for url in (
        "https://api.anthropic.com/api/oauth/usage",
        "https://api.anthropic.com/v1/messages/other",
        "https://api.anthropic.com/v1/messages/count_tokens/other",
        "https://api.anthropic.com.evil.test/v1/messages",
        "https://claude.ai/api/organizations",
    ):
        assert re.sub(pattern, replacement, url) == url
    for router in (
        "https://example.com",
        "http://user:pass@localhost",
        "http://localhost/path",
        "http://localhost/?secret=1",
    ):
        with pytest.raises(ValueError):
            launcher["proxy_command"](router, 19999, tmp_path)


def test_login_snapshot_excludes_refresh_and_leaves_source_intact(
    tmp_path, monkeypatch
):
    source = tmp_path / "source"
    source.mkdir()
    secure = tmp_path / "secure"
    secure.mkdir()
    oauth = {
        "accessToken": "toy-access",
        "refreshToken": "toy-refresh",
        "scopes": ["user:inference", "user:profile"],
        "expiresAt": 123,
    }
    credential = source / ".credentials.json"
    credential.write_text(
        json.dumps({"claudeAiOauth": oauth, "otherSecret": "never-copy"})
    )
    original = credential.read_bytes()
    (source / ".claude.json").write_text(
        json.dumps(
            {
                "oauthAccount": {"emailAddress": "user@example.com"},
                "hooks": "never-copy",
            }
        )
    )
    monkeypatch.setattr(launcher["sys"], "platform", "linux")
    launcher["bootstrap_login"](source, tmp_path / "client", secure)
    data = json.loads((secure / ".credentials.json").read_text())
    assert data == {
        "claudeAiOauth": {k: v for k, v in oauth.items() if k != "refreshToken"}
    }
    assert credential.read_bytes() == original
    assert (secure / ".credentials.json").stat().st_mode & 0o777 == 0o600
    assert "hooks" not in (tmp_path / "client/.claude.json").read_text()


def test_keychain_precedes_plaintext(tmp_path, monkeypatch):
    source = tmp_path / "source"
    source.mkdir()
    secure = tmp_path / "secure"
    secure.mkdir()
    (source / ".credentials.json").write_text(
        '{"claudeAiOauth":{"accessToken":"stale"}}'
    )
    monkeypatch.setattr(launcher["sys"], "platform", "darwin")
    monkeypatch.setattr(
        launcher["subprocess"],
        "run",
        lambda *a, **k: subprocess.CompletedProcess(
            [], 0, '{"claudeAiOauth":{"accessToken":"fresh","refreshToken":"private"}}'
        ),
    )
    launcher["bootstrap_login"](source, tmp_path / "client", secure)
    data = json.loads((secure / ".credentials.json").read_text())
    assert data == {"claudeAiOauth": {"accessToken": "fresh"}}


def test_client_has_first_party_url_and_isolated_storage(tmp_path, monkeypatch):
    monkeypatch.delenv("ANTHROPIC_CUSTOM_MODEL_OPTION", raising=False)
    monkeypatch.setenv("ANTHROPIC_BASE_URL", "http://old-router:1")
    monkeypatch.setenv("ANTHROPIC_AUTH_TOKEN", "toy-gateway")
    monkeypatch.setenv("CLAUDE_SECURESTORAGE_CONFIG_DIR", "/do-not-write")
    monkeypatch.setenv("CLAUDE_CODE_OAUTH_TOKEN_FILE_DESCRIPTOR", "123")
    monkeypatch.setenv("CLAUDE_CODE_HOST_CREDS_FILE", "/do-not-read")
    monkeypatch.setenv("CLAUDE_CODE_ACCOUNT_UUID", "wrong-account")
    monkeypatch.setenv("CLAUDE_CODE_SESSION_ACCESS_TOKEN", "wrong-session")
    monkeypatch.setenv("SESSION_INGRESS_URL", "https://wrong.test")
    env, serialized = launcher["client_environment"](
        tmp_path, 19999, tmp_path / "secure"
    )
    settings = json.loads(serialized)
    assert env["ANTHROPIC_BASE_URL"] == "https://api.anthropic.com"
    assert env["ANTHROPIC_AUTH_TOKEN"] == ""
    assert env["HTTPS_PROXY"] == "http://127.0.0.1:19999"
    assert env["SSL_CERT_FILE"] == env["NODE_EXTRA_CA_CERTS"]
    assert env["REQUESTS_CA_BUNDLE"] == env["SSL_CERT_FILE"]
    assert env["CLAUDE_SECURESTORAGE_CONFIG_DIR"] == str(tmp_path / "secure")
    assert env["ANTHROPIC_CUSTOM_MODEL_OPTION"] == "sol[1m]"
    assert env["CLAUDE_CODE_MAX_CONTEXT_TOKENS"] == "1000000"
    assert settings["env"]["ANTHROPIC_BASE_URL"] == env["ANTHROPIC_BASE_URL"]
    assert settings["env"]["ANTHROPIC_CUSTOM_MODEL_OPTION"] == env["ANTHROPIC_CUSTOM_MODEL_OPTION"]
    assert settings["env"]["CLAUDE_CODE_MAX_CONTEXT_TOKENS"] == "1000000"
    assert "disableAllHooks" not in settings
    assert "CLAUDE_CODE_OAUTH_TOKEN_FILE_DESCRIPTOR" not in env
    assert "CLAUDE_CODE_HOST_CREDS_FILE" not in env
    assert "CLAUDE_CODE_ACCOUNT_UUID" not in env
    assert "CLAUDE_CODE_SESSION_ACCESS_TOKEN" not in env
    assert "SESSION_INGRESS_URL" not in env


def test_client_keeps_custom_model_override_but_owns_context_window(tmp_path, monkeypatch):
    monkeypatch.setenv("ANTHROPIC_CUSTOM_MODEL_OPTION", "gpt-6-astra[1m]")
    monkeypatch.setenv("CLAUDE_CODE_MAX_CONTEXT_TOKENS", "200000")
    env, serialized = launcher["client_environment"](
        tmp_path, 19999, tmp_path / "secure"
    )
    settings = json.loads(serialized)
    assert env["ANTHROPIC_CUSTOM_MODEL_OPTION"] == "gpt-6-astra[1m]"
    assert settings["env"]["ANTHROPIC_CUSTOM_MODEL_OPTION"] == "gpt-6-astra[1m]"
    assert env["CLAUDE_CODE_MAX_CONTEXT_TOKENS"] == "1000000"
    assert settings["env"]["CLAUDE_CODE_MAX_CONTEXT_TOKENS"] == "1000000"


def test_metadata_refreshes_when_source_account_changes(tmp_path):
    metadata = tmp_path / ".claude.json"
    launcher["update_account_metadata"](
        metadata, {"oauthAccount": {"accountUuid": "account-a"}}
    )
    launcher["update_account_metadata"](
        metadata, {"oauthAccount": {"accountUuid": "account-b"}}
    )
    assert (
        json.loads(metadata.read_text())["oauthAccount"]["accountUuid"] == "account-b"
    )
    assert metadata.stat().st_mode & 0o777 == 0o600


def test_metadata_mirrors_home_preferences_but_keeps_account_caches(
    tmp_path, monkeypatch
):
    monkeypatch.setenv("HOME", str(tmp_path))
    (tmp_path / ".claude.json").write_text(
        json.dumps(
            {
                "editorMode": "vim",
                "oauthAccount": {"accountUuid": "home-account"},
                "cachedGrowthBookFeatures": {"flag": "home"},
            }
        )
    )
    metadata = tmp_path / "profile.json"
    metadata.write_text(json.dumps({"cachedGrowthBookFeatures": {"flag": "own"}}))
    launcher["update_account_metadata"](
        metadata, {"oauthAccount": {"accountUuid": "account-b"}}
    )
    data = json.loads(metadata.read_text())
    assert data["editorMode"] == "vim"
    assert data["cachedGrowthBookFeatures"] == {"flag": "own"}
    assert data["oauthAccount"] == {"accountUuid": "account-b"}


def test_folder_trusted_in_profile_survives_the_next_mirror(tmp_path, monkeypatch):
    monkeypatch.setenv("HOME", str(tmp_path))
    (tmp_path / ".claude.json").write_text(
        json.dumps({"projects": {"/home": {"hasTrustDialogAccepted": True}, "/new": {"allowedTools": []}}})
    )
    metadata = tmp_path / "profile.json"
    metadata.write_text(json.dumps({"projects": {"/new": {"hasTrustDialogAccepted": True}}}))
    launcher["update_account_metadata"](metadata, {})
    projects = json.loads(metadata.read_text())["projects"]
    assert projects["/new"] == {"allowedTools": [], "hasTrustDialogAccepted": True}
    assert projects["/home"]["hasTrustDialogAccepted"] is True


def test_launcher_flags_stay_before_the_prompt_separator():
    assert launcher["with_flags"](["--model", "x", "--", "-p looks like a flag"], "--chrome") == [
        "--model", "x", "--chrome", "--", "-p looks like a flag"]
    assert launcher["with_flags"](["hello"], "--chrome") == ["hello", "--chrome"]


def test_via_placeholder_login_comes_from_the_proxy_profile(tmp_path, monkeypatch):
    monkeypatch.setenv("HOME", str(tmp_path))
    seen = []

    class Opener:
        def open(self, request, timeout):
            seen.append(request.get_header("Authorization"))
            profile = {
                "account": {"email": "user@example.com", "uuid": "account-a"},
                "organization": {
                    "uuid": "org-a",
                    "organization_type": "claude_max",
                    "rate_limit_tier": "tier-a",
                },
            }
            return __import__("io").BytesIO(json.dumps(profile).encode())

    config, secure = tmp_path / "config", tmp_path / "secure"
    secure.mkdir()
    found, missing = launcher["profiles"](["work"], Opener(), tmp_path / "profiles.json")
    assert not missing
    launcher["placeholder_login"]("work", found["work"], config, secure)
    assert seen == ["Bearer proxy-account-work"]
    again, _ = launcher["profiles"](["work"], Opener(), tmp_path / "profiles.json")
    assert again == found and seen == ["Bearer proxy-account-work"]  # cached, no second request
    account = json.loads((config / ".claude.json").read_text())["oauthAccount"]
    assert account == {
        "emailAddress": "user@example.com",
        "accountUuid": "account-a",
        "organizationUuid": "org-a",
    }
    oauth = json.loads((secure / ".credentials.json").read_text())["claudeAiOauth"]
    assert oauth["accessToken"] == "proxy-account-work"
    assert oauth["subscriptionType"] == "max" and "refreshToken" not in oauth
    assert "user:profile" in oauth["scopes"]


def test_protected_state_symlinks_are_rejected(tmp_path):
    protected = Path.home() / ".claude"
    (tmp_path / "claude").symlink_to(protected, target_is_directory=True)
    script = Path(__file__).parents[1] / "scripts/claude-account-router"
    result = subprocess.run(
        [str(script), "--state-dir", str(tmp_path), "--", "--version"],
        check=False,
        capture_output=True,
        text=True,
    )
    assert result.returncode == 2
    assert "must be outside ~/.claude" in result.stderr


def test_cswap_selector_reads_without_switching_or_refreshing(tmp_path, monkeypatch):
    import sys
    from types import ModuleType, SimpleNamespace

    (tmp_path / "configs").mkdir()
    sequence = {
        "activeAccountNumber": "9",
        "accounts": {
            "1": {
                "email": "user@example.com",
                "uuid": "toy-account",
                "organizationUuid": "toy-org",
            }
        },
    }
    path = tmp_path / "sequence.json"
    path.write_text(json.dumps(sequence))
    original = path.read_bytes()
    calls = []
    credential_store = SimpleNamespace(
        _read_account_credentials=lambda slot, email: (
            calls.append((slot, email))
            or {
                "accessToken": "toy",
                "refreshToken": "never-copy",
                "scopes": ["user:profile", "user:inference"],
            }
        )
    )
    package = ModuleType("claude_swap")
    package.oauth = SimpleNamespace(
        extract_oauth_data=lambda raw: raw, is_oauth_token_expired=lambda _: False
    )
    credentials = ModuleType("claude_swap.credentials")
    credentials.CredentialStore = lambda _: credential_store
    models = ModuleType("claude_swap.models")
    models.Platform = SimpleNamespace(detect=lambda: "toy")
    paths = ModuleType("claude_swap.paths")
    paths.get_backup_root = lambda: tmp_path
    for name, module in (
        ("claude_swap", package),
        ("claude_swap.credentials", credentials),
        ("claude_swap.models", models),
        ("claude_swap.paths", paths),
    ):
        monkeypatch.setitem(sys.modules, name, module)
    secure = tmp_path / "secure"
    secure.mkdir()
    launcher["bootstrap_cswap"](1, tmp_path / "isolated", secure)
    assert calls == [("1", "user@example.com")]
    assert path.read_bytes() == original
    assert "refreshToken" not in (secure / ".credentials.json").read_text()
    assert (
        json.loads((tmp_path / "isolated/.claude.json").read_text())["oauthAccount"][
            "accountUuid"
        ]
        == "toy-account"
    )


def fake_cswap(monkeypatch, tmp_path, live_slot):
    """Expired slot 1 whose next read, after cswap's gate, is fresh."""
    import sys
    from types import ModuleType, SimpleNamespace

    (tmp_path / "configs").mkdir()
    account = {"email": "user@example.com", "uuid": "toy-account"}
    (tmp_path / "sequence.json").write_text(json.dumps({"accounts": {"1": account}}))
    stored = {"accessToken": "toy", "expiresAt": "old", "scopes": ["user:profile"]}
    consumed = []

    class Switcher:
        def current_account_number(self):
            return live_slot

        def consume_backup_grant(self, slot, email, raw):
            consumed.append((slot, email))
            stored["expiresAt"] = "new"
            return SimpleNamespace(error=None)

    modules = {
        "claude_swap": SimpleNamespace(
            oauth=SimpleNamespace(
                extract_oauth_data=lambda raw: dict(raw),
                is_oauth_token_expired=lambda at: at == "old",
            )
        ),
        "claude_swap.credentials": SimpleNamespace(
            CredentialStore=lambda _: SimpleNamespace(
                _read_account_credentials=lambda slot, email: stored
            )
        ),
        "claude_swap.models": SimpleNamespace(
            Platform=SimpleNamespace(detect=lambda: "toy")
        ),
        "claude_swap.paths": SimpleNamespace(get_backup_root=lambda: tmp_path),
        "claude_swap.switcher": SimpleNamespace(ClaudeAccountSwitcher=Switcher),
    }
    for name, attrs in modules.items():
        module = ModuleType(name)
        module.__dict__.update(vars(attrs))
        monkeypatch.setitem(sys.modules, name, module)
    secure = tmp_path / "secure"
    secure.mkdir()
    return secure, consumed


def test_cswap_expired_slot_refreshes_through_cswap_gate(tmp_path, monkeypatch):
    secure, consumed = fake_cswap(monkeypatch, tmp_path, live_slot="2")
    launcher["bootstrap_cswap"](1, tmp_path / "isolated", secure)
    assert consumed == [("1", "user@example.com")]
    assert (
        json.loads((secure / ".credentials.json").read_text())["claudeAiOauth"][
            "expiresAt"
        ]
        == "new"
    )


def test_cswap_expired_live_login_is_never_consumed(tmp_path, monkeypatch):
    secure, consumed = fake_cswap(monkeypatch, tmp_path, live_slot="1")
    with pytest.raises(ValueError, match="active default login"):
        launcher["bootstrap_cswap"](1, tmp_path / "isolated", secure)
    assert consumed == []
    assert not (secure / ".credentials.json").exists()


@pytest.mark.parametrize("all_endpoints", [False, True])
def test_real_forward_proxy_routes_and_streams(tmp_path, all_endpoints):
    if not shutil.which("mitmdump"):
        pytest.skip("install mitmproxy to exercise the real forward proxy")
    records = []
    release = threading.Event()

    class Handler(BaseHTTPRequestHandler):
        def do_GET(self):
            self.respond()

        def do_POST(self):
            self.respond()

        def respond(self):
            body = self.rfile.read(int(self.headers.get("Content-Length", 0)))
            records.append(
                (
                    self.server.label,
                    self.command,
                    self.path,
                    self.headers.get("Authorization"),
                    body,
                )
            )
            self.send_response(200)
            if self.path == "/v1/messages?stream=true":
                self.send_header("Content-Type", "text/event-stream")
                self.end_headers()
                self.wfile.write(b"data: first\n\n")
                self.wfile.flush()
                release.wait(5)
                self.wfile.write(b"data: last\n\n")
            else:
                self.end_headers()
                self.wfile.write(self.server.label.encode())

        def log_message(self, *_args):
            pass

    router = ThreadingHTTPServer(("127.0.0.1", 0), Handler)
    router.label = "router"
    account = ThreadingHTTPServer(("127.0.0.1", 0), Handler)
    account.label = "account"
    for server in (router, account):
        threading.Thread(target=server.serve_forever, daemon=True).start()
    with socket.socket() as sock:
        sock.bind(("127.0.0.1", 0))
        port = sock.getsockname()[1]
    command = launcher["proxy_command"](
        f"http://127.0.0.1:{router.server_port}", port, tmp_path, all_endpoints
    )
    # After the production rule, replace the remaining real host with the account
    # mock. Inference must already have left that host and cannot hit this rule.
    command += [
        "--map-remote",
        f"@!~m CONNECT@^https://api\\.anthropic\\.com@http://127.0.0.1:{account.server_port}",
    ]
    with (tmp_path / "proxy.log").open("w") as log:
        proxy = subprocess.Popen(command, stdout=log, stderr=log)
        try:
            ca = tmp_path / "ca/mitmproxy-ca-cert.pem"
            for _ in range(200):
                assert proxy.poll() is None, (tmp_path / "proxy.log").read_text()
                try:
                    with socket.create_connection(("127.0.0.1", port), timeout=0.1):
                        if ca.exists():
                            break
                except OSError:
                    pass
                time.sleep(0.05)
            curl = [
                "curl",
                "--silent",
                "--show-error",
                "--fail",
                "--max-time",
                "10",
                "--noproxy",
                "",
                "--proxy",
                f"http://127.0.0.1:{port}",
                "--cacert",
                str(ca),
                "-H",
                "Authorization: Bearer toy-token",
            ]
            for method, path, label in (
                ("POST", "/v1/messages?beta=true", "router"),
                ("POST", "/v1/messages/count_tokens", "router"),
                ("GET", "/api/oauth/usage", "account"),
                ("POST", "/v1/sessions/test/events", "account"),
                ("POST", "/v1/messages/lookalike", "account"),
                ("GET", "/v1/messages", "account"),
            ):
                if all_endpoints:
                    label = "router"
                result = subprocess.run(
                    [
                        *curl,
                        "-X",
                        method,
                        "--data-binary",
                        '{"model":"toy"}',
                        "https://api.anthropic.com" + path,
                    ],
                    check=False,
                    capture_output=True,
                )
                assert result.returncode == 0, (
                    result.stderr.decode(),
                    (tmp_path / "proxy.log").read_text(),
                )
                assert result.stdout.decode() == label
                assert records[-1] == (
                    label,
                    method,
                    path,
                    "Bearer toy-token",
                    b'{"model":"toy"}',
                )
            stream = subprocess.Popen(
                [
                    *curl,
                    "--no-buffer",
                    "--data",
                    "{}",
                    "https://api.anthropic.com/v1/messages?stream=true",
                ],
                stdout=subprocess.PIPE,
            )
            try:
                assert stream.stdout.readline() == b"data: first\n"
                assert not release.is_set()  # First SSE delivered before completion.
                release.set()
                assert b"data: last" in stream.communicate(timeout=5)[0]
                assert stream.returncode == 0
            finally:
                if stream.poll() is None:
                    stream.terminate()
                    stream.wait(timeout=5)
        finally:
            release.set()
            proxy.terminate()
            proxy.wait(timeout=5)
            for server in (router, account):
                server.shutdown()
                server.server_close()


def test_session_owned_router_relays_account_requests_and_exits(tmp_path):
    import os
    import sys

    binary = Path(__file__).parents[1] / "target/debug/claude-codex"
    if not shutil.which("mitmdump") or not binary.exists():
        pytest.skip("build claude-codex and install mitmproxy for launcher integration")

    class AccountHandler(BaseHTTPRequestHandler):
        def do_GET(self):
            assert self.path == "/api/oauth/usage"
            assert self.headers["Authorization"] == "Bearer toy-access"
            self.send_response(200)
            self.end_headers()
            self.wfile.write(b"ACCOUNT_RELAY_OK")

        def log_message(self, *_args):
            pass

    upstream = ThreadingHTTPServer(("127.0.0.1", 0), AccountHandler)
    threading.Thread(target=upstream.serve_forever, daemon=True).start()
    source = tmp_path / "source"
    source.mkdir()
    (source / ".credentials.json").write_text(
        json.dumps({"claudeAiOauth": {"accessToken": "toy-access"}})
    )
    fake_bin = tmp_path / "bin"
    fake_bin.mkdir()
    fake_claude = fake_bin / "claude"
    fake_claude.write_text(
        f"#!{sys.executable}\n"
        + """import os, subprocess
result = subprocess.run(['curl', '--silent', '--show-error', '--fail', '--max-time', '10', '--noproxy', '', '--proxy', os.environ['HTTPS_PROXY'], '--cacert', os.environ['NODE_EXTRA_CA_CERTS'], '-H', 'Authorization: Bearer toy-access', 'https://api.anthropic.com/api/oauth/usage'], check=True, capture_output=True)
assert result.stdout == b'ACCOUNT_RELAY_OK', result.stdout
print('ACCOUNT_RELAY_OK')
"""
    )
    fake_claude.chmod(0o700)
    state = tmp_path / "state"
    env = os.environ.copy()
    env["PATH"] = (
        str(fake_bin) + os.pathsep + str(binary.parent) + os.pathsep + env["PATH"]
    )
    env["CCP_ANTHROPIC_BASE_URL"] = f"http://127.0.0.1:{upstream.server_port}"
    env.pop("CCP_AUTH_TOKEN", None)
    try:
        result = subprocess.run(
            [
                sys.executable,
                str(Path(__file__).parents[1] / "scripts/claude-account-router"),
                "--start-router",
                "--login-from",
                str(source),
                "--state-dir",
                str(state),
                "--",
                "--version",
            ],
            env=env,
            check=False,
            capture_output=True,
            text=True,
            timeout=30,
        )
        assert result.returncode == 0, result.stderr
        assert "ACCOUNT_RELAY_OK" in result.stdout
        assert not list(state.glob("login-*"))
        match = re.search(
            r"Proxy listening on http://127\.0\.0\.1:(\d+)",
            next(state.glob("proxy-*.log")).read_text(),
        )
        assert match
        with socket.socket() as check:
            assert check.connect_ex(("127.0.0.1", int(match.group(1)))) != 0
    finally:
        upstream.shutdown()
        upstream.server_close()


def test_main_account_selection_and_saved_defaults(tmp_path):
    saved = tmp_path / "accounts.json"
    saved.write_text(
        json.dumps({"main": "work", "accounts": {"personal": 1, "work": 2}})
    )
    accounts, main = launcher["account_selection"]([], saved)
    assert accounts == {"personal": 1, "work": 2}
    assert main == "work"
    accounts, main = launcher["account_selection"](["work=3"], saved, "personal")
    assert accounts["work"] == 3 and main == "personal"
    for entries, main in (
        (["../escape=1"], None),
        (["work=1"], "absent"),
        (["work=relative"], None),
        (["work"], None),
        (["work=1", "Work=2"], None),
    ):
        with pytest.raises(ValueError):
            launcher["account_selection"](entries, main=main)
    for content in ("{}", "[]", '{"accounts":{}}', '{"accounts":[]}'):
        saved.write_text(content)
        with pytest.raises(ValueError, match="nonempty accounts"):
            launcher["account_selection"]([], saved)


def test_account_login_source_preserves_keychain_path_spelling(tmp_path):
    source = tmp_path / "source"
    source.mkdir()
    alias = tmp_path / "profile-link"
    alias.symlink_to(source, target_is_directory=True)
    accounts, main = launcher["account_selection"]([f"work={alias}"])
    assert main == "work" and accounts["work"] == alias
    assert accounts["work"] != source


def test_multi_account_snapshots_keep_ownership_and_report_expired(
    tmp_path, monkeypatch
):
    monkeypatch.setattr(launcher["sys"], "platform", "linux")
    sources = {}
    originals = {}
    for alias in ("work", "personal", "expired"):
        source = tmp_path / alias
        source.mkdir()
        (source / ".claude.json").write_text(
            json.dumps({"oauthAccount": {"accountUuid": alias}})
        )
        credential = source / ".credentials.json"
        credential.write_text(
            json.dumps(
                {
                    "claudeAiOauth": {
                        "accessToken": alias,
                        "refreshToken": "never-copy",
                        "scopes": ["user:profile"],
                        "expiresAt": 1
                        if alias == "expired"
                        else time.time() * 1000 + 60000,
                    }
                }
            )
        )
        sources[alias] = source
        originals[alias] = credential.read_bytes()
    state = tmp_path / "state"
    state.mkdir()
    login = tmp_path / "login"
    login.mkdir()
    manifest = launcher["snapshot_accounts"](sources, "personal", state, login)
    assert manifest["main"] == "personal"
    assert manifest["accounts"]["personal"]["config_dir"] == str(state / "claude")
    assert "error" in manifest["accounts"]["expired"]
    for alias in ("work", "personal"):
        row = manifest["accounts"][alias]
        credentials = json.loads(
            (Path(row["secure_storage_dir"]) / ".credentials.json").read_text()
        )
        assert credentials["claudeAiOauth"]["accessToken"] == alias
        assert "refreshToken" not in credentials["claudeAiOauth"]
        assert (
            json.loads((Path(row["config_dir"]) / ".claude.json").read_text())[
                "oauthAccount"
            ]["accountUuid"]
            == alias
        )
    assert all(
        (sources[alias] / ".credentials.json").read_bytes() == original
        for alias, original in originals.items()
    )


def test_generated_mcp_retains_other_servers_and_native_chrome(tmp_path):
    secure = tmp_path / "secure"
    secure.mkdir()
    (secure / ".credentials.json").write_text("{}")
    manifest = {
        "main": "work",
        "accounts": {
            "work": {"config_dir": "/toy/config", "secure_storage_dir": str(secure)}
        },
    }
    login = tmp_path / "login"
    login.mkdir()
    args = launcher["aggregate_mcp"](
        login,
        manifest,
        ["--chrome", "--model", "gpt-toy", "--mcp-config", "existing.json"],
    )
    assert args.count("--chrome") == 1 and "--no-chrome" not in args
    assert "existing.json" in args
    # The proxy aggregates the native Chrome bridge; no custom Chrome MCP hides it.
    assert "--disallowedTools" not in args
    config = json.loads((login / "mcp.json").read_text())
    assert set(config["mcpServers"]) == {"account-artifacts"}
    # The main client moves its own login into the keychain; Chrome reads a copy.
    copy = login / "work-chrome-secure"
    written = json.loads((login / "accounts.json").read_text())
    assert written["accounts"]["work"]["secure_storage_dir"] == str(copy)
    assert (copy / ".credentials.json").read_text() == "{}"
    assert manifest["accounts"]["work"]["secure_storage_dir"] == str(secure)
    assert (login / "accounts.json").stat().st_mode & 0o777 == 0o600


def test_native_chrome_selector_keeps_native_server_and_artifact_accounts(tmp_path, monkeypatch):
    import importlib.util
    import time
    from types import SimpleNamespace

    entries = {}
    for alias in ("work", "personal"):
        config = tmp_path / f"{alias}-config"
        secure = tmp_path / f"{alias}-secure"
        config.mkdir()
        secure.mkdir()
        (config / ".claude.json").write_text(json.dumps({"oauthAccount": {"accountUuid": f"00000000-0000-0000-0000-{1 if alias == 'work' else 2:012d}"}}))
        (secure / ".credentials.json").write_text(json.dumps({"claudeAiOauth": {"accessToken": f"token-{alias}", "scopes": ["user:profile"], "expiresAt": time.time() * 1000 + 60000}}))
        entries[alias] = {"config_dir": str(config), "secure_storage_dir": str(secure)}
    manifest = {"main": "work", "chrome_account": "personal", "accounts": entries}
    args = launcher["aggregate_mcp"](tmp_path, manifest, ["--model", "gpt-toy"])
    assert "--chrome" in args and "--disallowedTools" not in args
    artifact_manifest = json.loads((tmp_path / "accounts.json").read_text())
    assert set(artifact_manifest["accounts"]) == {"work"}
    chrome_manifest = tmp_path / "chrome-accounts.json"
    assert set(json.loads(chrome_manifest.read_text())["accounts"]) == {"work", "personal"}

    spec = importlib.util.spec_from_file_location("account_chrome_route", Path(__file__).parents[1] / "scripts/account_chrome_route.py")
    route_module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(route_module)
    monkeypatch.setattr(route_module, "ctx", SimpleNamespace(options=SimpleNamespace(chrome_account_manifest=str(chrome_manifest))))
    route = route_module.NativeChromeRoute()
    route.configure({"chrome_account_manifest"})
    assert route.target_id == "00000000-0000-0000-0000-000000000002"
    assert route.source_id == "00000000-0000-0000-0000-000000000001"

    command = launcher["proxy_command"](
        "http://127.0.0.1:18765", 19999, tmp_path, True, chrome_manifest
    )
    pattern = command[command.index("--allow-hosts") + 1]
    assert re.fullmatch(pattern, "bridge.claudeusercontent.com:443")
    assert not re.fullmatch(pattern, "bridge.claudeusercontent.com.evil.test:443")
    assert str(Path(__file__).parents[1] / "scripts/account_chrome_route.py") in command


def test_native_chrome_selector_rejects_unconfigured_account(tmp_path):
    result = subprocess.run(
        [
            str(Path(__file__).parents[1] / "scripts/claude-account-router"),
            "--chrome-account",
            "missing",
            "--state-dir",
            str(tmp_path),
        ],
        capture_output=True,
        text=True,
        check=False,
    )
    assert result.returncode == 2 and "must name a configured account" in result.stderr
    assert not list(tmp_path.iterdir())


def test_shared_profile_sets_aside_pre_share_copies(tmp_path, monkeypatch):
    pytest.importorskip("claude_swap")
    monkeypatch.setenv("HOME", str(tmp_path))
    (tmp_path / ".claude").mkdir()
    (tmp_path / ".claude/settings.json").write_text('{"shared": true}')
    profile = tmp_path / "state/claude"
    profile.mkdir(parents=True)
    (profile / "settings.json").write_text('{"own": true}')
    launcher["share_user_config"](profile)
    assert (profile / "settings.json").is_symlink()
    assert json.loads((profile / "settings.json").read_text()) == {"shared": True}
    (aside,) = (tmp_path / "state").glob("pre-share-*")
    assert json.loads((aside / "settings.json").read_text()) == {"own": True}


def test_caller_settings_merge_under_the_launcher(tmp_path):
    hooks = tmp_path / "hooks.json"
    hooks.write_text(
        json.dumps({"hooks": {"SessionStart": []}, "env": {"HTTPS_PROXY": "http://other:1", "KEEP": "1"}})
    )
    rest, extra = launcher["take_settings"](
        ["--resume", "x", "--settings", str(hooks), '--settings={"permissions": {}}']
    )
    assert rest == ["--resume", "x"]
    _, serialized = launcher["client_environment"](tmp_path, 19999, tmp_path / "secure", extra=extra)
    settings = json.loads(serialized)
    assert settings["hooks"] == {"SessionStart": []} and settings["permissions"] == {}
    assert settings["env"]["HTTPS_PROXY"] == "http://127.0.0.1:19999"
    assert settings["env"]["KEEP"] == "1" and settings["apiKeyHelper"] == ""
    with pytest.raises(ValueError):
        launcher["take_settings"](["--settings"])


def test_placeholder_names_the_remote_control_owner(tmp_path):
    seen = []

    class Opener:
        def open(self, request, timeout):
            seen.append(request.get_header("Authorization"))
            profile = {
                "account": {"email": "user@example.com", "uuid": "account-a"},
                "organization": {"uuid": "org-a", "organization_type": "claude_max"},
            }
            return __import__("io").BytesIO(json.dumps(profile).encode())

    secure = tmp_path / "secure"
    secure.mkdir()
    profile = launcher["profiles"](["work"], Opener(), tmp_path / "profiles.json")[0]["work"]
    launcher["placeholder_login"]("work", profile, tmp_path / "config", secure, "personal")
    oauth = json.loads((secure / ".credentials.json").read_text())["claudeAiOauth"]
    assert oauth["accessToken"] == "proxy-account-work+rc=personal"
    (tmp_path / "secure2").mkdir()
    launcher["placeholder_login"]("work", profile, tmp_path / "config2", tmp_path / "secure2", "work")
    oauth = json.loads((tmp_path / "secure2" / ".credentials.json").read_text())["claudeAiOauth"]
    assert oauth["accessToken"] == "proxy-account-work"


def test_folder_trusted_in_a_sibling_profile_is_trusted_here(tmp_path, monkeypatch):
    monkeypatch.setenv("HOME", str(tmp_path))
    (tmp_path / ".claude.json").write_text(json.dumps({"projects": {}}))
    accounts = tmp_path / "accounts"
    mine = accounts / "work" / "claude" / ".claude.json"
    other = accounts / "personal" / "claude" / ".claude.json"
    for p in (mine, other):
        p.parent.mkdir(parents=True)
    other.write_text(json.dumps({"projects": {"/repo": {"hasTrustDialogAccepted": True}}}))
    mine.write_text(json.dumps({"projects": {}}))
    torn = accounts / "client-a" / "claude" / ".claude.json"
    torn.parent.mkdir(parents=True)
    torn.write_text('{"projects": {"/half')
    launcher["update_account_metadata"](mine, {})
    assert json.loads(mine.read_text())["projects"]["/repo"]["hasTrustDialogAccepted"] is True
    # Outside the accounts layout there are no siblings, only unrelated state dirs.
    lone = tmp_path / "state" / "claude" / ".claude.json"
    lone.parent.mkdir(parents=True)
    (tmp_path / "other" / "claude").mkdir(parents=True)
    (tmp_path / "other" / "claude" / ".claude.json").write_text(
        json.dumps({"projects": {"/elsewhere": {"hasTrustDialogAccepted": True}}})
    )
    launcher["update_account_metadata"](lone, {})
    assert "/elsewhere" not in json.loads(lone.read_text())["projects"]


def test_private_flag_is_never_inherited_by_the_session(tmp_path, monkeypatch):
    monkeypatch.setenv("TCC_PRIVATE", "1")
    env, _ = launcher["client_environment"](tmp_path, 19999, tmp_path / "secure")
    assert "TCC_PRIVATE" not in env


@pytest.mark.parametrize("flag,env", [(["--private-remote-control"], None), ([], "1")])
def test_private_without_via_fails_closed(tmp_path, monkeypatch, flag, env):
    monkeypatch.delenv("TCC_PRIVATE", raising=False)
    if env:
        monkeypatch.setenv("TCC_PRIVATE", env)
    accounts = tmp_path / "accounts.json"
    accounts.write_text(json.dumps({"main": "work", "accounts": {"work": 2}}))
    key = tmp_path / "key"
    key.write_text("k" * 32)
    names = launcher["main"].__globals__
    monkeypatch.setattr(
        names["sys"],
        "argv",
        ["claude-account-router", "--accounts-file", str(accounts), "--state-dir", str(tmp_path / "state"),
         "--remote-control-backend", "http://127.0.0.1:8389", "--remote-control-key-file", str(key),
         *flag, "--", "--remote-control"],
    )
    with pytest.raises(SystemExit) as raised:
        launcher["main"]()
    assert raised.value.code == 2
    assert not (tmp_path / "state").exists()


@pytest.mark.parametrize(
    "flag,env,private",
    [
        (["--private-remote-control"], None, True),
        ([], "1", True),
        ([], None, False),
        ([], "0", False),
        (["--no-private-remote-control"], "1", False),
    ],
)
def test_private_session_marks_only_the_main_placeholder(tmp_path, monkeypatch, flag, env, private):
    monkeypatch.setenv("HOME", str(tmp_path))
    (tmp_path / ".claude.json").write_text("{}")
    if env:
        monkeypatch.setenv("TCC_PRIVATE", env)
    else:
        monkeypatch.delenv("TCC_PRIVATE", raising=False)
    seen, launched = [], []

    class Opener:
        def open(self, request, timeout):
            seen.append(request.get_header("Authorization"))
            profile = {
                "account": {"email": "user@example.com", "uuid": "account-a"},
                "organization": {"uuid": "org-a", "organization_type": "claude_max"},
            }
            return __import__("io").BytesIO(json.dumps(profile).encode())

    names = launcher["main"].__globals__
    monkeypatch.setitem(names, "share_user_config", lambda config: None)
    monkeypatch.setitem(names, "certificate_bundle", lambda ca: b"")
    monkeypatch.setitem(names, "ssl", __import__("types").SimpleNamespace(create_default_context=lambda **k: None))
    monkeypatch.setattr(names["urllib"].request, "build_opener", lambda *a: Opener())
    def launch(command, env):
        credential = Path(env["CLAUDE_SECURESTORAGE_CONFIG_DIR"]) / ".credentials.json"
        launched.append(json.loads(credential.read_text())["claudeAiOauth"]["accessToken"])
        return 0

    monkeypatch.setattr(names["subprocess"], "Popen", lambda command, env: __import__("types").SimpleNamespace(
        wait=lambda: launch(command, env), kill=lambda: None))
    accounts = tmp_path / "accounts.json"
    accounts.write_text(json.dumps({"main": "work", "remote_control": "personal", "accounts": {"work": 2, "personal": 1}}))
    monkeypatch.setattr(
        names["sys"],
        "argv",
        ["claude-account-router", "--accounts-file", str(accounts), "--state-dir", str(tmp_path / "state"),
         "--via", "http://127.0.0.1:18790", "--via-ca", str(tmp_path / "ca.pem"), *flag],
    )
    assert launcher["main"]() == 0
    suffix = "+private" if private else ""
    assert launched == [f"proxy-account-work+rc=personal{suffix}+chromes"]
    assert sorted(filter(None, seen)) == ["Bearer proxy-account-personal", "Bearer proxy-account-work"]


@pytest.mark.parametrize("selected", [None, "personal", "work"])
def test_via_native_chrome_is_opted_in_without_broadening_mcp_children(tmp_path, monkeypatch, selected):
    monkeypatch.setenv("HOME", str(tmp_path))
    (tmp_path / ".claude.json").write_text("{}")
    names = launcher["main"].__globals__
    captured = {}

    class Opener:
        def open(self, request, timeout):
            return __import__("io").BytesIO(json.dumps({
                "account": {"email": "user@example.com", "uuid": "account-a"},
                "organization": {"uuid": "org-a", "organization_type": "claude_max"},
            }).encode())

    def launch(command, env):
        credential = Path(env["CLAUDE_SECURESTORAGE_CONFIG_DIR"]) / ".credentials.json"
        captured["main"] = json.loads(credential.read_text())["claudeAiOauth"]["accessToken"]
        mcp_path = Path(command[command.index("--mcp-config") + 1])
        servers = json.loads(mcp_path.read_text())["mcpServers"]
        captured["servers"] = set(servers)
        args = servers["account-artifacts"]["args"]
        manifest = json.loads(Path(args[args.index("--manifest") + 1]).read_text())
        captured["children"] = {}
        for alias, entry in manifest["accounts"].items():
            path = Path(entry["secure_storage_dir"]) / ".credentials.json"
            oauth = json.loads(path.read_text())["claudeAiOauth"]
            captured["children"][alias] = oauth["accessToken"]
            assert "refreshToken" not in oauth and path.stat().st_mode & 0o777 == 0o600
        return 0

    monkeypatch.setitem(names, "share_user_config", lambda config: None)
    monkeypatch.setitem(names, "certificate_bundle", lambda ca: b"")
    monkeypatch.setitem(names, "ssl", __import__("types").SimpleNamespace(create_default_context=lambda **kwargs: None))
    monkeypatch.setattr(names["urllib"].request, "build_opener", lambda *args: Opener())
    monkeypatch.setattr(names["subprocess"], "Popen", lambda command, env: __import__("types").SimpleNamespace(
        wait=lambda: launch(command, env), kill=lambda: None))
    accounts = tmp_path / "accounts.json"
    accounts.write_text(json.dumps({"main": "work", "remote_control": "personal", "accounts": {"work": 2, "personal": 1}}))
    selection = ["--chrome-account", selected] if selected is not None else []
    monkeypatch.setattr(names["sys"], "argv", [
        "claude-account-router", "--accounts-file", str(accounts), "--state-dir", str(tmp_path / "state"),
        "--via", "http://127.0.0.1:18790", "--via-ca", str(tmp_path / "ca.pem"), *selection,
    ])
    assert launcher["main"]() == 0
    suffix = f"+chrome={selected}" if selected else "+chromes"
    assert captured["main"] == "proxy-account-work+rc=personal" + suffix
    assert captured["children"] == {"work": "proxy-account-work+chrome=work"}
    assert captured["servers"] == {"account-artifacts"}


def test_reach_tries_addresses_in_order_and_skips_closed_ones(tmp_path):
    import socket

    with socket.socket() as listener:
        listener.bind(("127.0.0.1", 0))
        listener.listen()
        port = listener.getsockname()[1]
        with socket.socket() as closed:
            closed.bind(("127.0.0.1", 0))
            dead = closed.getsockname()[1]
        with (tmp_path / "log").open("w") as log:
            url, tunnel = launcher["reach"]([f"http://127.0.0.1:{dead}", f"http://127.0.0.1:{port}"], log)
    assert (url, tunnel) == (f"http://127.0.0.1:{port}", None)


def test_reach_tunnel_resolves_with_the_system_resolver(tmp_path):
    argv_file = tmp_path / "argv.json"
    fake = tmp_path / "wstunnel"
    fake.write_text(f"""#!{shutil.which("python3")}
import json, socket, sys, time
json.dump(sys.argv[1:], open({str(argv_file)!r}, "w"))
port = int(sys.argv[sys.argv.index("-L") + 1].split(":")[2])
listener = socket.create_server(("127.0.0.1", port))
time.sleep(30)
""")
    fake.chmod(0o755)
    candidate = {"tunnel": "wss://proxy.example.com", "target": "127.0.0.1:18790",
                 "headers_file": str(tmp_path / "gate.headers"), "wstunnel": str(fake)}
    with (tmp_path / "log").open("w") as log:
        url, tunnel = launcher["reach"]([candidate, "http://127.0.0.1:9"], log)
    try:
        args = json.loads(argv_file.read_text())
        assert url.startswith("http://127.0.0.1:")
        assert args[args.index("--dns-resolver") + 1] == "system://0.0.0.0"
    finally:
        tunnel.terminate()
        tunnel.wait()


@pytest.mark.parametrize("model", ["astra", "sol-fast", "opus", "gpt-6-astra", "cursor-cli:auto"])
def test_explicit_model_defaults_to_client_context_hint(model):
    rest, _ = launcher["take_settings"](["--model", model, "-p", "hello"])
    assert rest == ["--model", model + "[1m]", "-p", "hello"]
    rest, _ = launcher["take_settings"](["--model=" + model])
    assert rest == ["--model=" + model + "[1m]"]


def test_explicit_context_and_user_picker_are_preserved(tmp_path, monkeypatch):
    monkeypatch.setenv("CLAUDE_CONFIG_DIR", str(tmp_path / "source"))
    picker = {"options": [{"model": "custom[200k]", "label": "Mine"}], "replaceBuiltInOptions": True}
    rest, extra = launcher["take_settings"]([
        "--model", "custom[200k]", "--settings", json.dumps({"modelPicker": picker}),
    ])
    _, serialized = launcher["client_environment"](tmp_path, 19999, tmp_path / "secure", extra=extra)
    settings = json.loads(serialized)
    assert rest == ["--model", "custom[200k]"]
    assert settings["modelPicker"]["replaceBuiltInOptions"] is True
    assert settings["modelPicker"]["options"][0] == picker["options"][0]
    models = {row["model"] for row in settings["modelPicker"]["options"]}
    assert {family + "[1m]" for family in ("astra", "sol", "luna", "terra", "opus", "sonnet", "haiku", "fable")} <= models
    assert all("behavesAs" not in row for row in settings["modelPicker"]["options"][1:])


def test_user_profile_picker_is_merged_without_writing_profile(tmp_path, monkeypatch):
    profile = tmp_path / "profile"
    profile.mkdir()
    raw = json.dumps({"modelPicker": {"options": [{"model": "profile-model", "label": "Profile"}]}})
    (profile / "settings.json").write_text(raw)
    monkeypatch.setenv("CLAUDE_CONFIG_DIR", str(profile))
    _, serialized = launcher["client_environment"](tmp_path, 19999, tmp_path / "secure")
    assert json.loads(serialized)["modelPicker"]["options"][0]["model"] == "profile-model"
    assert (profile / "settings.json").read_text() == raw


def test_picker_keeps_profile_and_cli_rows_with_cli_labels_winning(tmp_path, monkeypatch):
    profile = tmp_path / "profile"
    profile.mkdir()
    (profile / "settings.json").write_text(json.dumps({"modelPicker": {
        "options": [{"model": "mine", "label": "Saved"}, {"model": "sol[1m]", "label": "Old"}],
        "replaceBuiltInOptions": True,
    }}))
    monkeypatch.setenv("CLAUDE_CONFIG_DIR", str(profile))
    extra = {"modelPicker": {"options": [{"model": "sol[1m]", "label": "Chosen"}]}}
    _, serialized = launcher["client_environment"](tmp_path, 19999, tmp_path / "secure", extra=extra)
    picker = json.loads(serialized)["modelPicker"]
    assert picker["replaceBuiltInOptions"] is True
    rows = {row["model"]: row for row in picker["options"]}
    assert rows["mine"]["label"] == "Saved"
    assert rows["sol[1m]"]["label"] == "Chosen"
    assert len(picker["options"]) == len(rows)
    assert extra["modelPicker"]["options"] == [{"model": "sol[1m]", "label": "Chosen"}]


@pytest.mark.parametrize("prompt", [
    ["--model=astra"], ["--model", "astra"],
    ["--settings", '{"model":"astra"}'], ["--settings=not-a-file"],
])
def test_settings_and_model_parsing_stops_at_prompt_separator(prompt):
    forwarded = ["--model", "sol", "--", *prompt]
    rest, extra = launcher["take_settings"](forwarded)
    assert rest == ["--model", "sol[1m]", "--", *prompt]
    assert extra == {}


def test_picker_lists_every_router_model_after_saved_rows(tmp_path, monkeypatch):
    profile = tmp_path / "profile"
    profile.mkdir()
    (profile / "settings.json").write_text(json.dumps({"modelPicker": {"options": [{"model": "gemini-3-pro", "label": "Saved"}]}}))
    monkeypatch.setenv("CLAUDE_CONFIG_DIR", str(profile))
    served = ["claude-opus-5 (anthropic)", "gemini-3-pro (gemini)", "qwen-local (local)",
              "cursor-cli-plan (cursor-cli)", "cursor-cli:grok-high (cursor-cli)", "gpt-6.1-sol (codex)"]
    monkeypatch.setitem(launcher["client_environment"].__globals__, "served_models", lambda proxy_url, ca: served)
    _, serialized = launcher["client_environment"](tmp_path, 19999, tmp_path / "secure")
    rows = json.loads(serialized)["modelPicker"]["options"]
    assert rows[0] == {"model": "gemini-3-pro", "label": "Saved"}
    added = [row for row in rows if not row["model"].endswith("[1m]")][1:]
    assert added == [
        {"model": "gpt-6.1-sol", "label": "gpt-6.1-sol (codex)", "description": "codex via cc-proxy"},
        {"model": "cursor-cli-plan", "label": "cursor-cli-plan (cursor-cli)", "description": "cursor-cli via cc-proxy"},
        {"model": "cursor-cli:grok-high", "label": "cursor-cli:grok-high (cursor-cli)",
         "description": "cursor-cli via cc-proxy"},
        {"model": "qwen-local", "label": "qwen-local (local)", "description": "local via cc-proxy"},
    ]


def test_generated_rows_are_ordered_by_vendor_even_when_already_saved(tmp_path, monkeypatch):
    served = [f"{model} (cliproxyapi)" for model in (
        "kilo/nvidia/nemotron-3.5-lightning:free", "openrouter/z-ai/glm-5.4", "nvidia/moonshotai/kimi-k3.1-pro",
        "kimi-k3", "kilo/meta/muse-ember-1.1:free", "cursor:claude-opus-5-5-high", "grok-4.7", "composer-2.5",
        "gemini-4-neon", "sol", "gpt-5.5", "claude-opus-5-6")]
    saved = [{"model": name.rpartition(" (")[0], "description": "cliproxyapi via cc-proxy"} for name in served[:6]]
    (tmp_path / "settings.json").write_text(json.dumps({"modelPicker": {"options": [*saved, {"model": "mine"}]}}))
    monkeypatch.setenv("CLAUDE_CONFIG_DIR", str(tmp_path))
    models = [row["model"] for row in launcher["model_picker"]({}, served)["options"]]
    assert models[:2] == ["mine", "claude-opus-5-6"]
    assert set(models[2:4]) == {"sol", "gpt-5.5"}
    assert models[4] == "gemini-4-neon"
    assert set(models[5:8]) == {"cursor:claude-opus-5-5-high", "grok-4.7", "composer-2.5"}
    assert set(models[8:10]) == {"kimi-k3", "kilo/meta/muse-ember-1.1:free"}
    assert set(models[10:]) == {name.rpartition(" (")[0] for name in served[:3]}


def test_launcher_menu_never_lists_hidden_ids():
    rows = launcher["served_rows"](["cursor:composer-2.5 (cursor)", "cursor:gpt-5.5 (cursor)"])
    assert [row["model"] for row in rows] == ["cursor:gpt-5.5"]


def test_full_cursor_catalogue_fits_one_settings_argument_and_matches_the_synced_menu(tmp_path, monkeypatch):
    picker = runpy.run_path(str(Path(__file__).parents[1] / "scripts/claude-model-picker"))
    efforts = ("low", "medium", "high", "xhigh", "max", "high-thinking", "max-thinking", "high-fast")
    served = [f"cursor:vendor-model-{n}.{m}-{effort} (cursor)" for n in range(12) for m in range(5) for effort in efforts]
    served += [f"agy:gemini-4-{n}-high (agy)" for n in range(21)] + ["kimi-k3 (kimi)", "claude-opus-5 (anthropic)"]
    profile = tmp_path / "profile"
    profile.mkdir()
    stale = {"model": "cursor-cli:old", "label": "cursor-cli:old (cursor-cli)", "description": "cursor-cli via cc-proxy"}
    saved = picker["synced"]({"modelPicker": {"options": [{"model": "mine", "label": "Mine"}, stale]}},
                             launcher["served_rows"](served))
    (profile / "settings.json").write_text(json.dumps(saved))
    monkeypatch.setenv("CLAUDE_CONFIG_DIR", str(profile))
    monkeypatch.setitem(launcher["client_environment"].__globals__, "served_models", lambda proxy_url, ca: served)
    _, serialized = launcher["client_environment"](tmp_path, 19999, tmp_path / "secure")
    assert len(serialized.encode()) < 128 * 1024, len(serialized.encode())
    models = [row["model"] for row in json.loads(serialized)["modelPicker"]["options"]]
    assert len(models) == len(set(models))
    assert "cursor-cli:old" not in models
    expected = {name.rpartition(" (")[0] for name in served if not name.endswith("(anthropic)")}
    assert expected <= set(models)
    assert len([model for model in models if model.startswith("cursor:")]) == 480


def test_served_models_is_empty_when_the_router_cannot_be_asked(tmp_path):
    assert launcher["served_models"]("http://127.0.0.1:9", tmp_path / "missing.pem") == []


def test_certificate_bundle_keeps_public_roots_when_launched_from_a_routed_session(tmp_path, monkeypatch):
    import ssl

    proxy_ca = tmp_path / "ca.pem"
    proxy_ca.write_text(ssl.DER_cert_to_PEM_cert(ssl.create_default_context(cafile="/etc/ssl/certs/ca-certificates.crt").get_ca_certs(binary_form=True)[0]))
    earlier = tmp_path / "client-ca.pem"
    earlier.write_bytes(proxy_ca.read_bytes())
    for name in ("SSL_CERT_FILE", "NODE_EXTRA_CA_CERTS", "REQUESTS_CA_BUNDLE"):
        monkeypatch.setenv(name, str(earlier))
    bundle = launcher["certificate_bundle"](proxy_ca)
    assert bundle.count(b"BEGIN CERTIFICATE") > 50
    assert proxy_ca.read_bytes().strip() in bundle


VIA_DRIVER = """
import io, json, runpy, sys, types
names = runpy.run_path(sys.argv[1])["main"].__globals__
profile = {"account": {"email": "user@example.com", "uuid": "a"}, "organization": {"uuid": "o", "organization_type": "claude_max"}}
names["share_user_config"] = lambda config: None
names["certificate_bundle"] = lambda ca: b""
names["ssl"] = types.SimpleNamespace(create_default_context=lambda **k: None)
names["urllib"].request.build_opener = lambda *a: types.SimpleNamespace(open=lambda r, timeout: io.BytesIO(json.dumps(profile).encode()))
sys.argv = sys.argv[1:]
sys.exit(names["main"]())
"""


@pytest.mark.parametrize("name", ["SIGTERM", "SIGHUP"])
def test_a_stopped_via_launch_lets_claude_exit_and_leaves_no_login_folder(tmp_path, name):
    (tmp_path / ".claude.json").write_text("{}")
    (tmp_path / "bin").mkdir()
    claude = tmp_path / "bin/claude"
    claude.write_text(f"""#!/bin/sh
trap 'sleep 0.3; echo saved > {tmp_path}/saved; exit 7' TERM HUP
echo up > {tmp_path}/up
for _ in $(seq 200); do sleep 0.05; done
""")
    claude.chmod(0o755)
    accounts = tmp_path / "accounts.json"
    accounts.write_text(json.dumps({"main": "work", "accounts": {"work": 1}}))
    state = tmp_path / "state"
    process = subprocess.Popen(
        [sys.executable, "-c", VIA_DRIVER, str(Path(__file__).parents[1] / "scripts/claude-account-router"),
         "--accounts-file", str(accounts), "--state-dir", str(state),
         "--via", "http://127.0.0.1:9", "--via-ca", str(tmp_path / "ca.pem")],
        env={"HOME": str(tmp_path), "PATH": f"{tmp_path}/bin:/usr/bin:/bin"}, stderr=subprocess.PIPE, text=True)
    while not (tmp_path / "up").exists():
        assert process.poll() is None, process.stderr.read()
        time.sleep(0.05)
    assert list(state.rglob("login-*"))
    process.send_signal(getattr(signal, name))
    assert process.wait(15) == 7
    assert (tmp_path / "saved").exists()
    assert not list(state.rglob("login-*"))
