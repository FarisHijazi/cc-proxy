"""The agy account reader: parsing of real Cloud Code and `agy usage` replies, the CLI-first flow, and what never
leaks. Vendor readers are always stubs: with `run` and `call` injected, no test runs the CLI or reaches Google."""

import json
import runpy
import threading
import urllib.error
from pathlib import Path

import pytest

quota = runpy.run_path(str(Path(__file__).parents[1] / "scripts/account_agy_quota.py"), run_name="account_agy_quota")
NOW = 1_795_530_000.0  # 2026-11-24T14:20Z
# `run_path` hands back a COPY of a script's globals while its functions read the live one, so the reader's own
# module state (the `agy usage` gate) is reached through a function's `__globals__`, never through `quota`.
LIVE = quota["reset_cli_gate"].__globals__
NO_ACCOUNT = {"email": None, "plan": None, "plan_name": None, "paid_tier": None, "workspace": None, "signed_in": None}
SECRET = "SECRET-TOKEN-XYZ"


@pytest.fixture(autouse=True)
def _nothing_real(monkeypatch):
    """Each test starts with the `agy usage` gate open, no `agy` on this machine, no session file and none of the
    router's settings in the environment, so nothing real is ever run or read."""
    quota["reset_cli_gate"]()
    monkeypatch.setattr(quota["shutil"], "which", lambda name: None)
    monkeypatch.setenv("HOME", "/nonexistent-home-for-test")
    for name in ("CCP_AGY_BINARY", "CCP_AGY_API_TOKEN_FILE", "CCP_CONFIG_DIR", "XDG_CONFIG_HOME"):
        monkeypatch.delenv(name, raising=False)


# Captured from a live Antigravity Starter account (2026-11-24), per-model list trimmed.
SUMMARY = {"groups": [{"buckets": [
    {"bucketId": "3p-weekly", "displayName": "Weekly Limit Remaining", "window": "weekly",
     "resetTime": "2026-12-01T13:57:43Z", "remainingFraction": 0.916},
    {"bucketId": "3p-5h", "displayName": "Five Hour Limit Remaining", "window": "5h",
     "resetTime": "2026-11-24T18:57:43Z", "remainingFraction": 0.916}],
    "displayName": "Claude and GPT models",
    "description": "Models within this group: Claude Sonnet 4.6, Claude Opus 4.6, GPT-OSS 120B"}],
    "description": "Within each group, models share a weekly limit and a 5-hour limit."}
# Its per-model rows reset ~163 h after capture: there the reply described the WEEKLY window. On a free account
# (2026-12-20) the same rows reset five hours out. So their window depends on the account.
PER_MODEL = {"buckets": [
    {"resetTime": "2026-12-01T13:57:43Z", "tokenType": "WTUS", "modelId": "claude-sonnet-4-6", "remainingFraction": 0.916},
    {"resetTime": "2026-12-01T13:19:43Z", "tokenType": "WTUS", "modelId": "gemini-3-flash", "remainingFraction": 0.74}]}
# `agy usage --json` as the CLI prints it on a free account (2026-12-20). No email, no token: by design.
USAGE = {"status": "SUCCESS", "usage": {"total_tokens": 0}, "command": {"name": "usage", "data": {"groups": [
    {"name": "Gemini Models", "buckets": [
        {"id": "gemini-weekly", "name": "Weekly Limit Remaining", "window": "weekly", "remaining_fraction": 0.9040259718894958,
         "reset_time": "2026-12-21T14:59:43Z"},
        {"id": "gemini-5h", "name": "Five Hour Limit Remaining", "window": "5h", "remaining_fraction": 1,
         "reset_time": "2026-12-21T04:01:34Z"}]},
    {"name": "Claude and GPT models", "buckets": [
        {"id": "3p-weekly", "name": "Weekly Limit Remaining", "window": "weekly", "remaining_fraction": 1},
        {"id": "3p-5h", "name": "Five Hour Limit Remaining", "window": "5h", "remaining_fraction": 1}]}]}}}
USAGE_LABELS = ["Gemini Models · weekly", "Gemini Models · 5-hour", "Claude and GPT models · weekly",
                "Claude and GPT models · 5-hour"]
# A real loadCodeAssist reply (2026-12-20, a free account), emails and ids replaced.
ACCOUNT = json.loads((Path(__file__).parent / "fixtures/agy/cloudcode-account.json").read_text())
PLAN = {"plan": "free-tier", "plan_name": "Antigravity", "paid_tier": "g1-pro-tier", "workspace": False}


def usage_run(ran=None, reply=USAGE, ok=True):
    """A stand-in for `run()`: records the call, answers like `agy usage` would."""
    def run(argv, cwd, binary=None):
        if ran is not None:
            ran.append(argv)
        return json.dumps(reply), ok
    return run


def plan_call(calls=None):
    """A stand-in for the RPCs: the summary and the plan, recording what was called with which token."""
    def call(token, method):
        if calls is not None:
            calls.append((token, method))
        return ACCOUNT["loadCodeAssist"] if method == "loadCodeAssist" else SUMMARY
    return call


# ---- parsing ---------------------------------------------------------------------------------

def test_parses_the_live_starter_summary():
    q = quota["parse"](SUMMARY, PER_MODEL, NOW)
    assert q["at"] == NOW and q["source"].startswith("Antigravity")
    assert q["windows"] == [
        {"label": "Claude and GPT models · weekly", "used": 8.4, "limit": 100, "unit": "%", "resets_at": "2026-12-01T13:57:43Z"},
        {"label": "Claude and GPT models · 5-hour", "used": 8.4, "limit": 100, "unit": "%", "resets_at": "2026-11-24T18:57:43Z"}]


def test_the_per_model_reply_makes_no_meter_whatever_its_window():
    # Its rows' window varies by account (five hours on a free account, about a week on the Starter capture), so
    # no label for it can be true and it never becomes a window.
    assert quota["parse"]({"groups": []}, PER_MODEL, NOW)["windows"] == []
    assert quota["parse"](SUMMARY, None, NOW)["windows"] == quota["parse"](SUMMARY, PER_MODEL, NOW)["windows"]


def test_parse_ignores_malformed_groups_instead_of_raising():
    summary = {"groups": [None, 7, {"buckets": None}, {"displayName": "X", "buckets": [None, 3, "b"]},
                          {"displayName": "Gemini models", "buckets": [{"window": "weekly", "remainingFraction": 0.5}]}]}
    assert [w["label"] for w in quota["parse"](summary, None, NOW)["windows"]] == ["Gemini models · weekly"]
    assert quota["parse"](None, None, NOW)["windows"] == [] and quota["parse"]([], None, NOW)["windows"] == []


def test_the_note_names_a_missing_weekly_gemini_limit():
    missing = quota["parse"](SUMMARY, None, NOW)["note"]
    assert "Gemini weekly limit not in this reply" in missing and "agy usage" in missing
    complete = {"groups": [{"displayName": "Gemini models", "buckets": [{"window": "weekly", "remainingFraction": 0.5}]}]}
    assert quota["parse"](complete, None, NOW)["note"] == "one quota per agy login, shared by every client of it"


# Google omits the fraction when it is 0 (a proto3 default): a spent bucket arrives with no `remainingFraction`.
# It is the moment the card matters most, so it is shown as 100% used, never dropped as unreadable.
def test_an_omitted_fraction_is_a_spent_bucket_not_a_missing_one():
    summary = {"groups": [{"displayName": "Gemini Models", "buckets": [
        {"window": "weekly", "resetTime": "2026-12-21T14:59:43Z"},
        {"window": "5h", "remainingFraction": 0.4, "resetTime": "2026-12-21T05:02:46Z"}]}]}
    assert quota["parse"](summary, None, NOW)["windows"] == [
        {"label": "Gemini Models · weekly", "used": 100, "limit": 100, "unit": "%", "resets_at": "2026-12-21T14:59:43Z"},
        {"label": "Gemini Models · 5-hour", "used": 60, "limit": 100, "unit": "%", "resets_at": "2026-12-21T05:02:46Z"}]
    spent = {"status": "SUCCESS", "command": {"data": {"groups": [{"name": "Gemini Models", "buckets": [
        {"id": "gemini-weekly", "window": "weekly", "reset_time": "2026-12-21T14:59:43Z"}]}]}}}
    assert quota["parse_usage"](spent) == [
        {"label": "Gemini Models · weekly", "used": 100, "limit": 100, "unit": "%", "resets_at": "2026-12-21T14:59:43Z"}]


def test_a_bucket_with_no_fraction_and_no_reset_time_is_left_out():
    # With neither, nothing says it is a live window: unknown, not a full bar.
    cases = [({"groups": [{"displayName": "X", "buckets": [{"window": "weekly"}]}]}, None),
             ({"status": "SUCCESS", "command": {"data": {"groups": [{"name": "X", "buckets": [{"window": "weekly"}]}]}}}, "cli")]
    for reply, kind in cases:
        windows = quota["parse_usage"](reply) if kind else quota["parse"](reply, None, NOW)["windows"]
        assert windows == []


def test_unreadable_fractions_and_windows_are_left_out_not_zero():
    summary = {"groups": [{"displayName": "X", "buckets": [
        {"window": "5h", "remainingFraction": "1"}, {"window": "weekly", "remainingFraction": 2},
        {"window": "weekly", "remainingFraction": -0.1}, {"window": "weekly", "remainingFraction": True},
        {"window": "monthly", "remainingFraction": 0.5, "resetTime": "2026-12-21T00:00:00Z"}]}]}
    assert quota["parse"](summary, None, NOW)["windows"] == []


def test_a_window_named_twice_is_kept_once():
    summary = {"groups": [{"displayName": "X", "buckets": [{"window": "weekly", "remainingFraction": 1},
                                                          {"window": "weekly", "remainingFraction": 0}]}]}
    assert [w["used"] for w in quota["parse"](summary, None, NOW)["windows"]] == [0]


def test_the_cli_reply_yields_every_window_with_the_window_the_cli_names():
    assert quota["parse_usage"](USAGE) == [
        {"label": "Gemini Models · weekly", "used": 9.6, "limit": 100, "unit": "%", "resets_at": "2026-12-21T14:59:43Z"},
        {"label": "Gemini Models · 5-hour", "used": 0, "limit": 100, "unit": "%", "resets_at": "2026-12-21T04:01:34Z"},
        {"label": "Claude and GPT models · weekly", "used": 0, "limit": 100, "unit": "%", "resets_at": None},
        {"label": "Claude and GPT models · 5-hour", "used": 0, "limit": 100, "unit": "%", "resets_at": None}]


def test_malformed_cli_data_makes_no_meter_and_raises_nothing():
    for reply in (None, [], "x", 7, {"command": None}, {"command": []}, {"command": {"data": None}},
                  {"command": {"data": {"groups": [None, 3, {"name": "G", "buckets": None},
                                                    {"name": "G", "buckets": [None, "b", {"window": "weekly"}]}]}}}):
        assert quota["parse_usage"](reply) == []


def test_a_numeric_reset_time_becomes_none_not_a_crash():
    # A number reached the metrics exporter's fromisoformat and took the whole /metrics scrape down with a TypeError.
    reply = {"status": "SUCCESS", "command": {"data": {"groups": [{"name": "G", "buckets": [
        {"window": "weekly", "remaining_fraction": 0.5, "reset_time": 42}]}]}}}
    assert quota["parse_usage"](reply) == [{"label": "G · weekly", "used": 50, "limit": 100, "unit": "%", "resets_at": None}]


def test_plan_is_the_current_tier_and_the_paid_tier_is_only_named():
    assert quota["plan_of"](ACCOUNT["loadCodeAssist"]) == PLAN
    paid = {"currentTier": {"id": "g1-pro-tier", "name": "Google AI Pro"}, "paidTier": {"id": "g1-ultra-tier"},
            "isWorkspaceUser": True}
    assert quota["plan_of"](paid) == {"plan": "g1-pro-tier", "plan_name": "Google AI Pro", "paid_tier": "g1-ultra-tier",
                                      "workspace": True}
    for tier in (None, [], "free-tier", {"currentTier": "free-tier", "paidTier": [1], "isWorkspaceUser": "no"}):
        assert quota["plan_of"](tier) == {"plan": None, "plan_name": None, "paid_tier": None, "workspace": None}


# ---- the session file ------------------------------------------------------------------------

def test_the_session_file_is_read_and_its_expiry_respected(tmp_path):
    path = tmp_path / "antigravity-oauth-token"
    assert quota["read_token"](str(path), now=NOW) is None, "no file: unknown"
    path.write_text(json.dumps({"id_token_email": "user@example.com",
                                "token": {"access_token": "tok", "refresh_token": "a grant", "expiry": "2026-11-24T14:19:22.993603428Z"}}))
    assert quota["read_token"](str(path), now=NOW - 86400) == ("tok", False)
    assert quota["read_token"](str(path), now=NOW + 86400) == ("tok", True)
    access, expiry, email = quota["read_login_doc"](str(path))
    assert (access, email) == ("tok", "user@example.com"), "only the access token and the email are kept, never the grant"
    assert "a grant" not in json.dumps([access, expiry, email])
    path.write_text(json.dumps({"token": {"refresh_token": "only"}}))
    assert quota["read_token"](str(path)) is None and quota["read_login_doc"](str(path)) == (None, None, None)


def test_a_session_without_a_readable_expiry_is_lapsed_not_assumed_live(tmp_path):
    # Assumed live, an RPC with it would 401 and nothing would ever renew it; lapsed lets `agy usage` run.
    path = tmp_path / "antigravity-oauth-token"
    path.write_text(json.dumps({"token": {"access_token": "tok", "expiry": "not a date"}}))
    assert quota["read_token"](str(path), now=NOW) == ("tok", True)
    path.write_text(json.dumps({"token": {"access_token": "tok"}}))
    assert quota["read_token"](str(path), now=NOW) == ("tok", True)


def test_an_offset_expiry_is_read_in_its_own_zone(tmp_path):
    # agy writes the zone the machine is in; a token valid for another hour must not read as lapsed or over-live.
    path = tmp_path / "antigravity-oauth-token"
    path.write_text(json.dumps({"token": {"access_token": "tok", "expiry": "2026-11-24T09:20:00.5-05:00"}}))  # 14:20Z
    assert quota["read_token"](str(path), now=NOW - 60) == ("tok", False)
    assert quota["read_token"](str(path), now=NOW + 60) == ("tok", True)


def test_an_email_that_is_not_one_is_dropped(tmp_path):
    path = tmp_path / "antigravity-oauth-token"
    for email in (None, 7, "not-an-email", "a@b@c@d", " x@example.com\nY: injected"):
        path.write_text(json.dumps({"id_token_email": email, "token": {"access_token": "tok"}}))
        assert quota["read_login_doc"](str(path))[2] in (None, "x@example.com")
    path.write_text("{not json")
    assert quota["read_login_doc"](str(path)) == (None, None, None)


def test_each_agy_backend_reads_its_own_session_file(monkeypatch, tmp_path):
    cli, other = tmp_path / "cli-token", tmp_path / "other-token"
    doc = {"id_token_email": "user@example.com", "token": {"access_token": "tok", "expiry": "2026-11-24T15:00:00Z"}}
    cli.write_text(json.dumps(doc)), other.write_text(json.dumps(doc))
    monkeypatch.setitem(LIVE, "token_path", lambda: str(cli))
    assert quota["api_token_path"]() == str(cli), "no setting: the agy-api backend uses the CLI's session"
    monkeypatch.setenv("CCP_AGY_API_TOKEN_FILE", str(other))
    assert quota["api_token_path"]() == str(other)
    monkeypatch.delenv("CCP_AGY_API_TOKEN_FILE")
    (tmp_path / "config.json").write_text(json.dumps({"agyApi": {"tokenFile": str(other)}}))
    monkeypatch.setenv("CCP_CONFIG_DIR", str(tmp_path))
    assert quota["api_token_path"]() == str(other), "the router's own setting names it too"


# ---- the CLI ---------------------------------------------------------------------------------

def test_agy_binary_follows_the_router_s_order(monkeypatch, tmp_path):
    monkeypatch.setattr(quota["shutil"], "which", lambda name: None)
    monkeypatch.setenv("HOME", str(tmp_path))
    monkeypatch.delenv("XDG_CONFIG_HOME", raising=False)
    assert quota["agy_binary"]() is None, "nothing installed: None, and nothing is run"
    local = tmp_path / ".local" / "bin" / "agy"
    local.parent.mkdir(parents=True)
    local.write_text("#!/bin/sh\n"), local.chmod(0o755)
    assert quota["agy_binary"]() == str(local), "the installer's ~/.local/bin/agy, as the router falls back to it"
    monkeypatch.setenv("CCP_AGY_BINARY", "/opt/agy/bin/agy")
    assert quota["agy_binary"]() is None, "an absolute setting that is not executable is not used"
    custom = tmp_path / "custom-agy"
    custom.write_text("#!/bin/sh\n"), custom.chmod(0o755)
    monkeypatch.setenv("CCP_AGY_BINARY", str(custom))
    assert quota["agy_binary"]() == str(custom)
    monkeypatch.delenv("CCP_AGY_BINARY")
    monkeypatch.setenv("CCP_CONFIG_DIR", str(tmp_path))
    (tmp_path / "config.json").write_text(json.dumps({"agy": {"binary": str(custom)}}))
    assert quota["agy_binary"]() == str(custom), "agy.binary in the router's config, as the router reads it"


def test_run_passes_the_child_a_clean_environment_and_bounds_its_output(monkeypatch):
    import subprocess
    monkeypatch.setenv("HTTPS_PROXY", "http://account-proxy:18790")
    monkeypatch.setenv("ANTHROPIC_AUTH_TOKEN", "a secret of this process")
    monkeypatch.setenv("HOME", "/home/someone")
    monkeypatch.setenv("CCP_CONFIG_DIR", "/etc/ccp")
    spawned = []

    class Done:
        returncode, stdout, stderr = 0, '{"status":"SUCCESS"}', ""

    def fake(argv, **kw):
        spawned.append((argv, kw))
        return Done()
    monkeypatch.setattr(subprocess, "run", fake)
    assert quota["run"](["agy", "usage", "--json"], "/empty/dir", binary="/opt/agy") == ('{"status":"SUCCESS"}', True)
    argv, kw = spawned[0]
    assert argv == ["/opt/agy", "usage", "--json"]
    assert kw["cwd"] == "/empty/dir" and kw["timeout"] == quota["CLI_TIMEOUT"] and kw["stdin"] is subprocess.DEVNULL
    assert kw["check"] is False and kw["errors"] == "replace", "bytes that are not UTF-8 never raise"
    env = kw["env"]
    assert env["HOME"] == "/home/someone" and env["CCP_CONFIG_DIR"] == "/etc/ccp", "what agy needs to find its session"
    for name in ("HTTPS_PROXY", "HTTP_PROXY", "ALL_PROXY", "https_proxy", "ANTHROPIC_AUTH_TOKEN"):
        assert name not in env, f"{name} is not the CLI's business: it must reach Google its own way"


def test_run_never_spawns_without_a_binary_and_reports_failures_by_kind(monkeypatch):
    import subprocess
    spawned = []
    monkeypatch.setattr(subprocess, "run", lambda argv, **kw: spawned.append(argv))
    assert quota["run"](["agy", "usage", "--json"], "/") is None and spawned == []
    monkeypatch.setattr(subprocess, "run", lambda argv, **kw: (_ for _ in ()).throw(subprocess.TimeoutExpired(argv, 40)))
    with pytest.raises(OSError, match="^TimeoutExpired$"):
        quota["run"](["agy", "usage", "--json"], "/", binary="/opt/agy"), "the kind only: a path or URL never enters text"
    monkeypatch.setattr(subprocess, "run", lambda argv, **kw: (_ for _ in ()).throw(OSError("secret /path/x")))
    with pytest.raises(OSError, match="^OSError$"):
        quota["run"](["agy", "usage", "--json"], "/", binary="/opt/agy")


def test_cli_quota_classifies_failures_in_its_own_words():
    assert quota["cli_quota"](NOW, run=lambda argv, cwd, binary=None: None)["error"] == "agy usage: agy not found"
    assert quota["cli_quota"](NOW, run=lambda *a, **k: ("not json", True))["error"] == "agy usage: no readable reply"
    assert quota["cli_quota"](NOW, run=lambda *a, **k: ("", False))["error"] == "agy usage: the CLI exited with an error"
    assert quota["cli_quota"](NOW, run=lambda *a, **k: ("[]", True))["error"] == "agy usage: unrecognised reply"
    assert quota["cli_quota"](NOW, run=lambda *a, **k: ('{"status":"SUCCESS","command":{"data":{"groups":[]}}}', True))["error"] \
        == "agy usage: no quota reported"
    signed_out = quota["cli_quota"](NOW, run=lambda *a, **k: (
        json.dumps({"status": "ERROR", "error_message": "You are not signed in. Run `agy login`."}), False))
    assert signed_out["error"] == "agy usage: not signed in, says the CLI" and signed_out["signed_out"] is True


def test_no_vendor_text_ever_reaches_the_card():
    # Neither the CLI's message nor anything else is forwarded: a proxy URL, a path, an account or a new
    # credential in the CLI's reply is classified or dropped, never shown.
    leak = "http://user:pass@10.0.0.1:8080 /home/faris/.gemini/x someone@example.com ya29.NEWSECRET"
    reply = json.dumps({"status": "ERROR", "error_message": leak})
    for ok in (True, False):
        result = quota["cli_quota"](NOW, run=lambda *a, reply=reply, ok=ok: (reply, ok))
        assert result["windows"] == [] and result["error"].startswith("agy usage: ")
        for forbidden in ("10.0.0.1", "pass@", "faris", "someone@", "ya29", "NEWSECRET", "http"):
            assert forbidden not in json.dumps(result), forbidden
    # A window's name is the one vendor string the card shows. It is kept only when it is a plain short name:
    # anything with markup, a space-separated path or an address in it is replaced by the neutral one (and the
    # card escapes what it shows regardless).
    hostile = {"status": "SUCCESS", "command": {"data": {"groups": [
        {"name": leak, "buckets": [{"window": "weekly", "remaining_fraction": 0.5}]},
        {"name": "Gemini Models", "buckets": [{"window": "weekly", "remaining_fraction": 0.5}]}]}}}
    labels = [w["label"] for w in quota["cli_quota"](NOW, run=lambda *a, **k: (json.dumps(hostile), True))["windows"]]
    assert labels == ["Models · weekly", "Gemini Models · weekly"]
    for forbidden in ("10.0.0.1", "pass@", "faris", "someone@", "ya29", "<", ">"):
        assert forbidden not in json.dumps(labels), forbidden


def test_a_window_name_is_shown_only_when_it_is_a_plain_name():
    reply = {"status": "SUCCESS", "command": {"data": {"groups": [{"name": "Gemini Models <b>x</b>", "buckets": [
        {"window": "weekly", "remaining_fraction": 0.5}]}]}}}
    label = quota["cli_quota"](NOW, run=lambda *a, **k: (json.dumps(reply), True))["windows"][0]["label"]
    assert label == "Models · weekly", "markup is not a name: the neutral one is used (and the card escapes it anyway)"


def test_the_cli_runs_at_most_once_per_interval_under_threads():
    quota["reset_cli_gate"]()
    assert quota["cli_allowed"](1000.0) and not quota["cli_allowed"](1000.0 + quota["CLI_EVERY_S"] - 1)
    assert quota["cli_allowed"](1000.0 + quota["CLI_EVERY_S"])
    quota["reset_cli_gate"]()
    start, won = threading.Barrier(16), []

    def try_gate():
        start.wait()
        if quota["cli_allowed"](5000.0):
            won.append(1)
    threads = [threading.Thread(target=try_gate) for _ in range(16)]
    for t in threads:
        t.start()
    for t in threads:
        t.join()
    assert won == [1], "sixteen readers at once: exactly one runs the CLI"
    # A clock that jumps backwards does not lock the gate for longer than the interval.
    quota["reset_cli_gate"]()
    assert quota["cli_allowed"](9000.0) and quota["cli_allowed"](9000.0 - 400), "an earlier 'now' opens it again"


# ---- the flow --------------------------------------------------------------------------------

def test_no_session_is_unknown_and_nothing_is_read_or_run():
    ran, called = [], []
    assert quota["agy_quota"](NOW, run=lambda *a, **k: ran.append(a), call=lambda *a: called.append(a)) is None
    assert quota["agy_quota"](NOW, run=None, call=lambda *a: called.append(a), path="/nonexistent/session") is None
    assert ran == [] and called == []


def test_the_cli_is_the_primary_source_even_with_a_live_token():
    ran, calls = [], []
    result = quota["agy_quota"](NOW, login=("tok", False), run=usage_run(ran), call=plan_call(calls),
                                login_doc={"id_token_email": "user@example.com"})
    assert ran == [["agy", "usage", "--json"]]
    assert [w["label"] for w in result["windows"]] == USAGE_LABELS, "every window, the weekly Gemini one included"
    assert result["source"].startswith("Antigravity CLI") and result["account"] == {**PLAN, "email": "user@example.com", "signed_in": None}
    assert calls == [("tok", "loadCodeAssist")], "the plan, and nothing else: the quota RPCs are not needed"


def test_without_a_cli_the_rpcs_answer_and_say_the_gemini_weekly_limit_is_missing():
    calls = []
    result = quota["agy_quota"](NOW, login=("tok", False), run=None, call=plan_call(calls),
                                login_doc={"id_token_email": "user@example.com"})
    assert [m for _, m in calls] == ["retrieveUserQuotaSummary", "loadCodeAssist"]
    assert [w["label"] for w in result["windows"]] == ["Claude and GPT models · weekly", "Claude and GPT models · 5-hour"]
    assert "Gemini weekly limit not in this reply" in result["note"]
    assert result["account"] == {**PLAN, "email": "user@example.com", "signed_in": None}


def test_a_lapsed_token_is_renewed_by_the_cli_and_the_plan_read_with_what_it_wrote(tmp_path, monkeypatch):
    monkeypatch.setenv("HOME", str(tmp_path))
    path = tmp_path / ".gemini" / "antigravity-cli" / "antigravity-oauth-token"
    path.parent.mkdir(parents=True)

    def write(expiry, access):
        path.write_text(json.dumps({"id_token_email": "user@example.com", "token": {"access_token": access, "expiry": expiry}}))
    # NOW is 2026-11-24T14:20Z: the stored token lapsed an hour before, and the CLI writes one valid an hour after.
    write("2026-11-24T13:20:00Z", SECRET)
    calls = []

    def renewing(argv, cwd, binary=None):
        write("2026-11-24T15:20:00.123456789Z", "RENEWED-TOKEN-ABC")
        return json.dumps(USAGE), True
    result = quota["agy_quota"](NOW, run=renewing, call=plan_call(calls))
    assert [w["label"] for w in result["windows"]] == USAGE_LABELS
    assert calls == [("RENEWED-TOKEN-ABC", "loadCodeAssist")], "the plan is read with the renewed token, never the lapsed one"
    text = json.dumps(result)
    assert SECRET not in text and "RENEWED-TOKEN-ABC" not in text and result["account"]["email"] == "user@example.com"


def test_a_lapsed_token_with_no_cli_is_an_expired_unknown_that_still_reads_the_plan():
    calls = []
    result = quota["agy_quota"](NOW, login=(SECRET, True), run=None, call=plan_call(calls),
                                login_doc={"id_token_email": "user@example.com"})
    assert "error" in result and "expired" not in result["error"]
    assert calls == [("SECRET-TOKEN-XYZ", "loadCodeAssist")], "the quota RPCs are skipped with a lapsed token"
    assert result["account"]["plan"] == "free-tier" and result["account"]["signed_in"] is None


def test_while_the_gate_holds_the_cli_back_the_rpcs_answer_and_say_so():
    # Another card's read just took the gate. It keeps its OWN monotonic clock, so it is closed on that clock;
    # a finished run must still be reported, or a reader with a lapsed token would wait for nothing.
    assert quota["cli_allowed"]()
    quota["cli_finished"]()
    ran = []
    result = quota["agy_quota"](NOW, login=("tok", False), run=usage_run(ran), call=plan_call())
    assert ran == [] and [w["label"] for w in result["windows"]] == ["Claude and GPT models · weekly", "Claude and GPT models · 5-hour"]
    assert "agy usage not run again" in result["note"]


def test_a_quota_failure_does_not_cost_the_plan():
    def call(token, method):
        if method == "retrieveUserQuotaSummary":
            raise urllib.error.HTTPError("https://x", 503, "secret vendor text", {}, None)
        return ACCOUNT["loadCodeAssist"]
    result = quota["agy_quota"](NOW, login=(SECRET, False), run=None, call=call, login_doc={"id_token_email": "user@example.com"})
    assert result["error"] == "agy quota unknown (retrieveUserQuotaSummary HTTP 503)"
    assert result["account"]["plan"] == "free-tier" and "windows" not in result, "unknown: no list that could read as zero"
    assert "secret" not in json.dumps(result) and SECRET not in json.dumps(result)


def test_the_cli_saying_signed_out_is_signed_out():
    result = quota["agy_quota"](NOW, login=("tok", False), run=lambda *a, **k: (
        json.dumps({"status": "ERROR", "error_message": "You are not signed in. Run `agy login`."}), False), call=plan_call())
    assert result["account"]["signed_in"] is False and "windows" not in result
    assert result["error"] == "agy usage: not signed in, says the CLI"


def test_a_401_from_google_is_signed_out_even_with_a_live_looking_token():
    def refused(token, method):
        raise urllib.error.HTTPError("https://x", 401, "UNAUTHENTICATED", {}, None)
    result = quota["agy_quota"](NOW, login=("tok", False), run=None, call=refused, login_doc={"id_token_email": "user@example.com"})
    assert result["account"]["signed_in"] is False and "run `agy login`" in result["error"]


def test_a_lapsed_token_or_a_transport_failure_proves_nothing_about_the_sign_in():
    def down(token, method):
        raise urllib.error.URLError("down")
    result = quota["agy_quota"](NOW, login=("tok", True), run=None, call=down, login_doc={"id_token_email": "user@example.com"})
    assert result["account"]["signed_in"] is None and result["account"]["email"] == "user@example.com"
    assert result["error"] == "agy quota unknown (loadCodeAssist: URLError)"


def test_a_malformed_cli_reply_never_raises_and_keeps_the_account():
    for reply in (None, [], {"command": {"data": {"groups": [None]}}}, {"command": {"data": {"groups": [{"buckets": [3]}]}}}):
        result = quota["agy_quota"](NOW, login=("tok", False), run=lambda *a, reply=reply: (json.dumps(reply), True), call=plan_call(),
                                    login_doc={"id_token_email": "user@example.com"})
        assert result["account"]["email"] == "user@example.com" and result["windows"], "the RPCs answer instead"
        assert result["note"].endswith(")") and "agy usage" in result["note"]


def test_every_failure_keeps_the_secret_out():
    def leak_everywhere(token, method):
        raise urllib.error.HTTPError("https://x", 403, f"forbidden user@example.com {SECRET}", {}, None)
    def ran(*a, **k):
        raise OSError(f"cannot run at /home/x {SECRET}")
    results = [quota["agy_quota"](NOW, login=(SECRET, True), run=ran, call=leak_everywhere, login_doc={"id_token_email": "u@example.com"}),
               quota["agy_quota"](NOW, login=(SECRET, True), run=None, call=leak_everywhere),
               quota["agy_quota"](NOW, login=(SECRET, False), run=lambda *a, **k: (json.dumps({"error_message": SECRET}), True), call=leak_everywhere)]
    for result in results:
        text = json.dumps(result)
        assert SECRET not in text and "forbidden" not in text and "/home/x" not in text


# ---- the dashboard ---------------------------------------------------------------------------

def dashboard():
    """The dashboard module, with every vendor reader but agy stubbed through the functions' live globals
    (patching the dict `run_path` returns is a silent no-op that would run the real readers)."""
    ui = runpy.run_path(str(Path(__file__).parents[1] / "scripts/account_ui.py"), run_name="account_ui")
    live = ui["Dashboard"].provider_quota.__globals__
    real = {name: live[name] for name in ("agy_quota", "codex_quota", "kimi_quota", "zai_quota", "minimax_quota",
                                          "grok_quota", "cursor_quota", "cursor_backend_token", "agy_token_path", "agy_api_token_path")}
    for name in real.keys() - {"agy_quota", "agy_token_path", "agy_api_token_path"}:
        live[name] = lambda **_: None
    return ui, live, real


def test_the_dashboard_shows_the_account_on_both_agy_cards_from_one_session(monkeypatch):
    ui, live, real = dashboard()
    paths = []

    def reader(path=None):
        paths.append(path)
        return {"source": "s", "at": NOW, "windows": [{"label": "L", "used": 1, "limit": 100, "unit": "%", "resets_at": None}],
                "account": {**PLAN, "email": "user@example.com", "signed_in": True}}
    try:
        live["agy_quota"], live["agy_token_path"], live["agy_api_token_path"] = reader, lambda: "/sessions/cli", lambda: "/sessions/cli"
        board = ui["Dashboard"].__new__(ui["Dashboard"])
        board.cache, board.providers = {}, dict
        quotas = board.provider_quota()
    finally:
        live.update(real)
    assert paths == ["/sessions/cli", "/sessions/cli"], "each card asks for ITS backend's session file"
    assert quotas["agy"] == quotas["agy-api"] and quotas["agy"]["account"]["email"] == "user@example.com"
    assert quotas["codex"] is None and quotas["kimi"] is None, "every other reader was the stub"


def test_two_agy_sessions_show_two_accounts_not_one_copied_twice(monkeypatch):
    ui, live, real = dashboard()

    def reader(path=None):
        who = "cli@example.com" if path == "/sessions/cli" else "direct@example.com"
        return {"source": "s", "at": NOW, "windows": [], "account": {**PLAN, "email": who}}
    try:
        live["agy_quota"], live["agy_token_path"], live["agy_api_token_path"] = reader, lambda: "/sessions/cli", lambda: "/sessions/other"
        board = ui["Dashboard"].__new__(ui["Dashboard"])
        board.cache, board.providers = {}, dict
        quotas = board.provider_quota()
    finally:
        live.update(real)
    assert (quotas["agy"]["account"]["email"], quotas["agy-api"]["account"]["email"]) == ("cli@example.com", "direct@example.com")


def test_on_a_lapsed_token_both_agy_cards_still_show_quota(monkeypatch, tmp_path):
    """Found by review: the two cards used to race on the `agy usage` gate, so one showed quota and the other
    'not run again' for five minutes. With one session file (the usual case) one read's CLI run renews the token
    and the other reads the RPCs with what the CLI wrote; either way NEITHER card ends in an error. Thread order
    decides which read runs the CLI, so this asserts on both cards, not on which one won."""
    monkeypatch.setenv("HOME", str(tmp_path))
    path = tmp_path / ".gemini" / "antigravity-cli" / "antigravity-oauth-token"
    path.parent.mkdir(parents=True)

    def write(access, expiry):
        path.write_text(json.dumps({"id_token_email": "user@example.com", "token": {"access_token": access, "expiry": expiry}}))
    # NOW is 2026-11-24T14:20Z: the stored token lapsed an hour before; the CLI writes one valid an hour after.
    for _ in range(6):
        quota["reset_cli_gate"]()
        write(SECRET, "2026-11-24T13:20:00Z")
        ui, live, real = dashboard()

        def renewing(argv, cwd, binary=None):
            write("RENEWED-TOKEN-ABC", "2026-11-24T15:20:00.123456789Z")  # what the CLI does under its own lock
            return json.dumps(USAGE), True
        try:
            live["agy_quota"] = lambda path=None: quota["agy_quota"](NOW, run=renewing, call=plan_call())
            board = ui["Dashboard"].__new__(ui["Dashboard"])
            board.cache, board.providers = {}, dict
            quotas = board.provider_quota()
        finally:
            live.update(real)
        for name in ("agy", "agy-api"):
            assert "error" not in quotas[name], (name, quotas[name].get("error"))
            assert quotas[name]["account"]["plan"] == "free-tier" and quotas[name]["account"]["email"] == "user@example.com"
            assert SECRET not in json.dumps(quotas[name]) and "RENEWED-TOKEN-ABC" not in json.dumps(quotas[name])
        assert sorted(len(q["windows"]) for q in (quotas["agy"], quotas["agy-api"])) == [2, 4], \
            "one read ran the CLI (every window), the other answered from the RPCs (the summary's two)"


def test_a_stub_patched_into_the_dict_run_path_returns_does_not_take():
    # The trap that hid the race above: run_path's dict is a copy, the functions read the live globals.
    ui = runpy.run_path(str(Path(__file__).parents[1] / "scripts/account_ui.py"), run_name="account_ui")
    assert "agy_quota" in ui and ui["agy_quota"].__globals__ is not ui
