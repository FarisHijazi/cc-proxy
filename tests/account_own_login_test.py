"""Shared (grants) mode and profile sharing run on our own code: claude_swap must never be imported."""

import json
import os
import sys
import time
from pathlib import Path

import pytest
from account_inject_test import module, request
from account_router_test import launcher

UUID_A = "11111111-1111-4111-8111-111111111111"
grants = module._grants


@pytest.fixture
def no_cswap(monkeypatch):
    for name in [n for n in sys.modules if n == "claude_swap" or n.startswith("claude_swap.")]:
        monkeypatch.delitem(sys.modules, name)
    monkeypatch.setitem(sys.modules, "claude_swap", None)


def test_profile_shares_everything_but_per_profile_items(tmp_path, monkeypatch, no_cswap):
    monkeypatch.setenv("HOME", str(tmp_path))
    home = tmp_path / ".claude"
    (home / "skills").mkdir(parents=True)
    dotfiles = tmp_path / "dotfiles.json"
    dotfiles.write_text('{"shared": true}')
    (home / "settings.json").symlink_to(dotfiles)
    for name in (".credentials.json", ".claude.json", ".cswap-shared.json", "CLAUDE.md"):
        (home / name).write_text("{}")
    for name in ("sessions", "ide", "statsig", "backups"):
        (home / name).mkdir()
    (home / "history.jsonl").write_text("one\n")
    profile = tmp_path / "state/claude"
    (profile / "projects/p").mkdir(parents=True)
    (profile / "projects/p/own.jsonl").write_text("mine")
    (profile / "history.jsonl").write_text("one\ntwo\n")
    (profile / "skills").mkdir()
    (profile / "gone").symlink_to(tmp_path / "missing")
    (profile / ".credentials.json").write_text("own")
    launcher["share_user_config"](profile)
    linked = {p.name: os.readlink(p) for p in profile.iterdir() if p.is_symlink()}
    assert linked == {
        "settings.json": str(dotfiles), "skills": str(home / "skills"), "CLAUDE.md": str(home / "CLAUDE.md"),
        "history.jsonl": str(home / "history.jsonl"), "projects": str(home / "projects"),
    }
    assert (profile / ".credentials.json").read_text() == "own"
    assert (home / "history.jsonl").read_text() == "one\ntwo\n"
    assert (home / "projects/p/own.jsonl").read_text() == "mine"
    (aside,) = (tmp_path / "state").glob("pre-share-*")
    assert [p.name for p in aside.iterdir()] == ["skills"]
    launcher["share_user_config"](profile)
    assert {p.name: os.readlink(p) for p in profile.iterdir() if p.is_symlink()} == linked


def test_profile_mirrors_user_mcp_servers(tmp_path, monkeypatch, no_cswap):
    monkeypatch.setenv("HOME", str(tmp_path))
    (tmp_path / ".claude.json").write_text(json.dumps({"mcpServers": {"a": {"command": "x"}}}))
    profile = tmp_path / "accounts/a/claude/.claude.json"
    profile.parent.mkdir(parents=True)
    profile.write_text(json.dumps({"mcpServers": {"old": {}}, "oauthAccount": {"emailAddress": "a@example.com"}}))
    launcher["update_account_metadata"](profile, {})
    assert json.loads(profile.read_text())["mcpServers"] == {"a": {"command": "x"}}
    (tmp_path / ".claude.json").write_text("{}")
    launcher["update_account_metadata"](profile, {})
    assert "mcpServers" not in json.loads(profile.read_text())


def credentials(**oauth):
    return json.dumps({"claudeAiOauth": {"accessToken": "old", "expiresAt": 1, "scopes": ["user:inference"], **oauth},
                       "mcpOAuth": {"keep": True}})


def test_refresh_posts_the_grant_and_keeps_unowned_fields(no_cswap):
    sent = []

    def post(body):
        sent.append(body)
        return 200, {"access_token": "new", "refresh_token": "next", "expires_in": 3600, "scope": "a b",
                     "account": {"uuid": UUID_A}, "organization": {"uuid": "org"}}

    outcome = grants["default_refresh"](credentials(refreshToken="r1"), post=post)
    assert outcome.error is None and sent == [
        {"grant_type": "refresh_token", "refresh_token": "r1", "client_id": grants["CLAUDE_CLIENT_ID"]}]
    doc = json.loads(outcome.credentials)
    oauth = doc["claudeAiOauth"]
    assert (oauth["accessToken"], oauth["refreshToken"], oauth["scopes"]) == ("new", "next", ["a", "b"])
    assert (oauth["accountUuid"], oauth["organizationUuid"]) == (UUID_A, "org")
    assert abs(oauth["expiresAt"] - (time.time() + 3600) * 1000) < 5000 and doc["mcpOAuth"] == {"keep": True}
    same = grants["default_refresh"](credentials(refreshToken="r1"), post=lambda body: (200, {
        "access_token": "new", "expires_in": 60}))
    assert json.loads(same.credentials)["claudeAiOauth"]["refreshToken"] == "r1"


@pytest.mark.parametrize("answer, error", [
    ((400, {"error": "invalid_grant"}), "invalid_grant"),
    ((401, {"error": "invalid_client"}), "invalid_client"),
    ((400, {"error": "invalid_request", "error_description": "invalid_grant"}), "http_400"),
    ((500, {"error": "invalid_grant"}), "http_500"),
    ((429, None), "http_429"),
    ((200, None), "malformed_response"),
    ((200, {"access_token": "new"}), "malformed_response"),
])
def test_refresh_outcomes(answer, error, no_cswap):
    outcome = grants["default_refresh"](credentials(refreshToken="r1"), post=lambda body: answer)
    assert outcome == grants["Outcome"](None, error)
    assert (error in grants["DEAD"]) == (error == "invalid_grant")


def test_refresh_without_a_grant_or_network(no_cswap):
    def down(body):
        raise OSError("unreachable")

    refresh = grants["default_refresh"]
    assert refresh(credentials(refreshToken="r1"), post=down).error == "network"
    assert refresh(credentials(), post=down).error == "no_refresh_token"
    assert refresh("not json", post=down).error == "malformed_credentials"
    assert "no_refresh_token" in grants["DEAD"]


def test_setup_tokens_are_shared_logins_that_never_refresh():
    login = grants["claude_login"](json.dumps({"claudeAiOauth": {"accessToken": "setup"}}))
    assert login.access == "setup" and login.refresh is None
    assert login.expires - grants["MARGIN_MS"] > time.time() * 1000
    with pytest.raises(grants["GrantsUnavailable"]):
        grants["claude_login"](json.dumps({"claudeAiOauth": {"accessToken": "x", "refreshToken": "r"}}))


class Shared:
    """The shared store's surface that account_inject uses, without PostgreSQL."""

    def __init__(self, uuid=UUID_A):
        self.uuid, self.reads, self.seeded = uuid, [], []

    def current(self, alias, stale=None):
        self.reads.append((alias, stale))
        oauth = {"accessToken": f"token-{alias}", "refreshToken": "r", "expiresAt": time.time() * 1000 + 3_600_000}
        return json.dumps({"claudeAiOauth": {**oauth, "accountUuid": self.uuid}})

    parse = staticmethod(grants["claude_login"])

    def seed(self, alias, credentials, replace=False, newer_only=False):
        self.seeded.append(alias)
        return 2

    def reconcile_all(self):
        pass


def shared_inject(monkeypatch, tmp_path):
    for name, value in (("CCP_GRANTS_DSN", "postgresql://unused"), ("CCP_GRANTS_NAMESPACE", "unit")):
        monkeypatch.setenv(name, value)
    key = tmp_path / "grants.key"
    key.write_text("A" * 43 + "=")
    key.chmod(0o600)
    monkeypatch.setenv("CCP_GRANTS_KEY_FILE", str(key))
    monkeypatch.setenv("HOME", str(tmp_path))
    inject = module.AccountInject()
    inject.grants = Shared()
    return inject


def test_shared_mode_serves_adopts_and_identifies_without_cswap(monkeypatch, tmp_path, no_cswap):
    inject = shared_inject(monkeypatch, tmp_path)
    (tmp_path / ".claude").mkdir()
    (tmp_path / ".claude/.credentials.json").write_text(credentials(refreshToken="live"))
    (tmp_path / ".claude.json").write_text(json.dumps({"oauthAccount": {"emailAddress": "A@example.com"}}))
    accounts = tmp_path / "accounts.json"
    accounts.write_text(json.dumps({"accounts": {"a@example.com": "1", "b@example.com": "2"}}))
    inject.read_accounts(accounts)
    assert inject.grants.seeded == ["a@example.com"]
    assert "oauthAccount" not in json.loads((tmp_path / ".claude.json").read_text())
    for _ in range(50):
        flow = request("Bearer proxy-account-b@example.com")
        inject.requestheaders(flow)
        if flow.response is None:
            break
        time.sleep(0.05)
    assert flow.request.headers["authorization"] == "Bearer token-b@example.com"
    assert inject.identity("b@example.com") == UUID_A
    inject.rejected("b@example.com", "token-b@example.com")
    assert inject.stale == {"b@example.com": "token-b@example.com"}


def test_a_live_setup_token_is_left_alone(tmp_path, no_cswap):
    store = Shared()
    (tmp_path / ".claude").mkdir()
    live = json.dumps({"claudeAiOauth": {"accessToken": "setup"}})
    (tmp_path / ".claude/.credentials.json").write_text(live)
    module.adopt_live_login(store, "a@example.com", tmp_path)
    assert store.seeded == [] and (tmp_path / ".claude/.credentials.json").read_text() == live
