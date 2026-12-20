"""agy quota read helper: parsing of real Cloud Code replies, and unknown vs error."""

import json
import runpy
import urllib.error
from pathlib import Path

import pytest

quota = runpy.run_path(str(Path(__file__).parents[1] / "scripts/account_agy_quota.py"), run_name="account_agy_quota")
NOW = 1_795_530_000.0  # 2026-11-24T14:20Z
# `run_path` hands back a COPY of the script's globals while its functions read the live one, so the reader's
# own module state (the `agy usage` gate) is reached through a function's `__globals__`, never through `quota`.
LIVE = quota["reset_cli_gate"].__globals__


@pytest.fixture(autouse=True)
def _fresh_cli_gate():
    """`agy usage` runs at most once per 5 minutes per process; each test starts with that gate open."""
    LIVE["LAST_CLI_RUN"] = None

# Captured from a live Antigravity Starter account (2026-11-24), per-model list trimmed.
SUMMARY = {"groups": [{"buckets": [
    {"bucketId": "3p-weekly", "displayName": "Weekly Limit Remaining", "window": "weekly",
     "resetTime": "2026-12-01T13:57:43Z", "remainingFraction": 0.916},
    {"bucketId": "3p-5h", "displayName": "Five Hour Limit Remaining", "window": "5h",
     "resetTime": "2026-11-24T18:57:43Z", "remainingFraction": 0.916}],
    "displayName": "Claude and GPT models",
    "description": "Models within this group: Claude Sonnet 4.6, Claude Opus 4.6, GPT-OSS 120B"}],
    "description": "Within each group, models share a weekly limit and a 5-hour limit."}
PER_MODEL = {"buckets": [
    {"resetTime": "2026-12-01T13:57:43Z", "tokenType": "WTUS", "modelId": "claude-sonnet-4-6", "remainingFraction": 0.916},
    {"resetTime": "2026-12-01T13:19:43Z", "tokenType": "WTUS", "modelId": "gemini-3-flash", "remainingFraction": 0.74},
    {"resetTime": "2026-12-01T13:19:43Z", "tokenType": "WTUS", "modelId": "gemini-3.8-flash-tiered", "remainingFraction": 0.74},
    {"tokenType": "WTUS", "modelId": "tab_flash_lite_preview", "remainingFraction": 1}]}


def test_parses_live_starter_replies():
    q = quota["parse"](SUMMARY, PER_MODEL, NOW)
    assert q["at"] == NOW and q["source"].startswith("Antigravity")
    assert q["windows"] == [
        {"label": "Claude and GPT models · weekly", "used": 8.4, "limit": 100, "unit": "%", "resets_at": "2026-12-01T13:57:43Z"},
        {"label": "Claude and GPT models · 5-hour", "used": 8.4, "limit": 100, "unit": "%", "resets_at": "2026-11-24T18:57:43Z"},
        {"label": "Gemini models · 5-hour", "used": 26.0, "limit": 100, "unit": "%", "resets_at": "2026-12-01T13:19:43Z"},
    ]


def test_a_summary_gemini_group_wins_over_per_model_buckets():
    summary = {"groups": [{"displayName": "Gemini models", "buckets": [{"window": "weekly", "remainingFraction": 0.5}]}]}
    assert [w["label"] for w in quota["parse"](summary, PER_MODEL, NOW)["windows"]] == ["Gemini models · weekly"]


# The per-model reply carries only the five-hour bucket of each model (measured 2026-12-20: every Gemini row
# shared one fraction and one reset time, while the CLI's /usage showed a separate weekly Gemini bucket), so
# it is labelled as that window, never as the whole Gemini quota.
def test_per_model_gemini_is_the_five_hour_window():
    labels = [w["label"] for w in quota["parse"]({"groups": []}, PER_MODEL, NOW)["windows"]]
    assert labels == ["Gemini models · 5-hour"]


# Measured 2026-12-20 on a free account: no RPC readable with the CLI's token carries the Gemini weekly bucket
# (only `agy usage` shows it), so the card says that window is unknown instead of looking complete.
def test_a_missing_gemini_weekly_window_is_named_unknown():
    note = quota["parse"](SUMMARY, PER_MODEL, NOW)["note"]
    assert "Gemini weekly limit unknown" in note and "agy usage" in note
    complete = {"groups": [{"displayName": "Gemini models", "buckets": [{"window": "weekly", "remainingFraction": 0.5},
                                                                       {"window": "5h", "remainingFraction": 0.5}]}]}
    assert "Gemini weekly limit unknown" not in quota["parse"](complete, None, NOW)["note"]


# Every reply shape: the note is decided by the weekly Gemini bucket alone (a weekly bucket implies a Gemini
# group), and the per-model five-hour meter appears only when the summary has no Gemini group at all.
def test_the_note_and_the_per_model_meter_follow_the_weekly_gemini_bucket():
    no_group = {"groups": [{"displayName": "Claude and GPT models", "buckets": [{"window": "weekly", "remainingFraction": 0.5}]}]}
    weekly = {"groups": [{"displayName": "Gemini models", "buckets": [{"window": "weekly", "remainingFraction": 0.5}]}]}
    hourly_only = {"groups": [{"displayName": "Gemini models", "buckets": [{"window": "5h", "remainingFraction": 0.5}]}]}
    gemini = {"buckets": [{"modelId": "gemini-3-flash", "remainingFraction": 0.25, "resetTime": "2026-12-21T04:00:00Z"}]}
    base = "one quota per agy login, shared by every client of it"
    unknown = base + "; Gemini weekly limit unknown here (only `agy usage` reports it on a free account)"
    cases = [(no_group, gemini, unknown, ["Claude and GPT models · weekly", "Gemini models · 5-hour"]),
             (no_group, None, unknown, ["Claude and GPT models · weekly"]),
             (weekly, None, base, ["Gemini models · weekly"]),
             (weekly, gemini, base, ["Gemini models · weekly"]),
             (hourly_only, None, unknown, ["Gemini models · 5-hour"]),
             (hourly_only, gemini, unknown, ["Gemini models · 5-hour"])]
    for summary, per_model, note, labels in cases:
        result = quota["parse"](summary, per_model, NOW)
        assert (result["note"], [w["label"] for w in result["windows"]]) == (note, labels), (summary, per_model)


def test_unreadable_fractions_are_left_out_not_zero():
    summary = {"groups": [{"displayName": "X", "buckets": [{"window": "5h"}, {"window": "weekly", "remainingFraction": "1"},
                                                           {"window": "weekly", "remainingFraction": 2}]}]}
    assert quota["parse"](summary, {"buckets": [{"modelId": "gemini-x", "remainingFraction": 0.5}]}, NOW)["windows"] == []


def test_token_file_is_read_and_expiry_respected(tmp_path):
    path = tmp_path / "antigravity-oauth-token"
    assert quota["read_token"](str(path)) is None
    path.write_text(json.dumps({"token": {"access_token": "tok", "expiry": "2026-11-24T14:19:22.993603428Z"}}))
    assert quota["read_token"](str(path), now=NOW - 86400) == ("tok", False)
    assert quota["read_token"](str(path), now=NOW + 86400) == ("tok", True)
    path.write_text(json.dumps({"token": {"refresh_token": "only"}}))
    assert quota["read_token"](str(path)) is None


NO_ACCOUNT = {"email": None, "plan": None, "plan_name": None, "upgrade_to": None, "workspace": None}

# An explicit login never reads this machine's token file, so no test depends on (or prints) the real account.
def test_no_login_is_unknown_and_expired_is_an_error_without_a_call(tmp_path, monkeypatch):
    calls = []
    monkeypatch.setenv("HOME", str(tmp_path))
    assert quota["agy_quota"](NOW, call=lambda *a: calls.append(a)) is None
    assert quota["agy_quota"](NOW, login=("tok", True), call=lambda *a: calls.append(a), run=None) == {
        "error": "agy access token expired; the `agy` CLI renews it on its next use", "account": NO_ACCOUNT}
    assert calls == []


def test_vendor_failures_are_sanitized():
    def refuse(token, method):
        raise urllib.error.HTTPError("https://x", 403, "secret vendor text SECRET-TOKEN-XYZ", {}, None)
    result = quota["agy_quota"](NOW, login=("SECRET-TOKEN-XYZ", False), call=refuse)
    assert result == {"error": "retrieveUserQuotaSummary HTTP 403", "account": NO_ACCOUNT}

    def broken(token, method):
        raise ValueError("SECRET-TOKEN-XYZ leaked")
    result = quota["agy_quota"](NOW, login=("SECRET-TOKEN-XYZ", False), call=broken)
    assert result == {"error": "retrieveUserQuotaSummary: ValueError", "account": NO_ACCOUNT}
    assert "SECRET-TOKEN-XYZ" not in json.dumps(result)


def test_per_model_failure_keeps_the_summary():
    def call(token, method):
        if method == "retrieveUserQuota":
            raise OSError("down")
        return SUMMARY
    windows = quota["agy_quota"](NOW, login=("tok", False), call=call)["windows"]
    assert [w["label"] for w in windows] == ["Claude and GPT models · weekly", "Claude and GPT models · 5-hour"]


# A real loadCodeAssist reply (2026-12-20, a free account), emails and ids replaced.
ACCOUNT = json.loads((Path(__file__).parent / "fixtures/agy/cloudcode-account.json").read_text())


def test_plan_and_email_from_loadcodeassist_and_the_token_file():
    doc = {"id_token_email": "user@example.com", "token": {"access_token": "tok", "expiry": "2026-12-21T00:01:29Z"}}
    calls = []

    def call(token, method):
        calls.append(method)
        return ACCOUNT["quotaSummary"] if method == "retrieveUserQuotaSummary" else ACCOUNT["loadCodeAssist"]
    result = quota["agy_quota"](NOW, login=("SECRET-TOKEN-XYZ", False), call=call, login_doc=doc)
    assert result["account"] == {"email": "user@example.com", "plan": "free-tier", "plan_name": "Antigravity",
                                 "upgrade_to": "Google AI Pro", "workspace": False}
    assert calls[:1] == ["retrieveUserQuotaSummary"] and "loadCodeAssist" in calls


def test_a_paid_plan_reads_from_the_tier_google_marks_paid():
    tier = json.loads(json.dumps(ACCOUNT["loadCodeAssist"]))
    tier["currentTier"] = {"id": "g1-pro-tier", "name": "Google AI Pro"}
    tier["paidTier"] = {"id": "g1-ultra-tier", "name": "Google AI Ultra"}
    assert quota["plan_of"](tier) == {"plan": "g1-pro-tier", "plan_name": "Google AI Pro", "upgrade_to": "Google AI Ultra",
                                      "workspace": False}
    # paidTier names the NEXT tier up, so it is only "the plan" while currentTier says so.
    assert quota["plan_of"](ACCOUNT["loadCodeAssist"])["plan"] == "free-tier"


def test_plan_failure_keeps_the_quota_and_leaks_nothing():
    def call(token, method):
        if method == "loadCodeAssist":
            raise urllib.error.HTTPError("https://x", 403, "forbidden user@example.com SECRET-TOKEN-XYZ", {}, None)
        return SUMMARY
    result = quota["agy_quota"](NOW, login=("SECRET-TOKEN-XYZ", False), call=call,
                                login_doc={"id_token_email": "user@example.com"})
    assert [w["label"] for w in result["windows"]] == ["Claude and GPT models · weekly", "Claude and GPT models · 5-hour"]
    # The quota survives; the account is named, the plan is unknown and says why, without the vendor's words.
    assert result["account"] == {"email": "user@example.com", "plan": None, "plan_name": None, "upgrade_to": None,
                                 "workspace": None, "error": "loadCodeAssist HTTP 403"}
    text = json.dumps(result)
    assert "SECRET-TOKEN-XYZ" not in text and "forbidden" not in text


def test_expired_token_still_names_the_account():
    result = quota["agy_quota"](NOW, login=("SECRET-TOKEN-XYZ", True), login_doc={"id_token_email": "user@example.com"},
                                run=lambda *a, **k: None)
    assert result["error"].startswith("agy access token expired") and result["account"]["email"] == "user@example.com"
    assert "SECRET-TOKEN-XYZ" not in json.dumps(result)


# `agy usage --json` (agy 1.5.22+), as the CLI prints it on a free account (2026-12-20), ids and emails absent by design.
USAGE = {"status": "SUCCESS", "usage": {"total_tokens": 0}, "command": {"name": "usage", "data": {"groups": [
    {"name": "Gemini Models", "buckets": [
        {"id": "gemini-weekly", "name": "Weekly Limit Remaining", "window": "weekly", "remaining_fraction": 0.9040259718894958,
         "reset_time": "2026-12-21T14:59:43Z"},
        {"id": "gemini-5h", "name": "Five Hour Limit Remaining", "window": "5h", "remaining_fraction": 1,
         "reset_time": "2026-12-21T04:01:34Z"}]},
    {"name": "Claude and GPT models", "buckets": [
        {"id": "3p-weekly", "name": "Weekly Limit Remaining", "window": "weekly", "remaining_fraction": 1},
        {"id": "3p-5h", "name": "Five Hour Limit Remaining", "window": "5h", "remaining_fraction": 1}]}]}}}


def test_an_expired_token_is_renewed_by_the_official_cli_command(tmp_path, monkeypatch):
    """The CLI owns the refresh: its own `agy usage` is the only thing run, and only once the token lapsed."""
    monkeypatch.setenv("HOME", str(tmp_path))
    path = tmp_path / ".gemini/antigravity-cli/antigravity-oauth-token"
    path.parent.mkdir(parents=True)

    def write(expiry, access="SECRET-TOKEN-XYZ"):
        path.write_text(json.dumps({"id_token_email": "user@example.com",
                                    "token": {"access_token": access, "expiry": expiry}}))
    # agy writes RFC3339 with nanoseconds. NOW is 2026-11-24T14:20Z: the stored token lapsed an hour before it,
    # and the CLI writes one that lasts an hour after.
    write("2026-11-24T13:20:00Z")
    ran, rpcs = [], []

    def run(argv, cwd):
        ran.append(argv)
        write("2026-11-24T15:20:00.123456789Z", access="RENEWED-TOKEN-ABC")  # what the CLI does under its own lock
        return json.dumps(USAGE)
    def call(token, method):
        rpcs.append((token, method))
        return ACCOUNT["loadCodeAssist"]
    result = quota["agy_quota"](NOW, run=run, call=call)
    assert ran == [["agy", "usage", "--json"]]
    assert [w["label"] for w in result["windows"]] == [
        "Gemini Models · weekly", "Gemini Models · 5-hour", "Claude and GPT models · weekly", "Claude and GPT models · 5-hour"]
    assert result["windows"][0] == {"label": "Gemini Models · weekly", "used": 9.6, "limit": 100, "unit": "%",
                                    "resets_at": "2026-12-21T14:59:43Z"}
    assert result["source"].startswith("Antigravity CLI") and "Gemini weekly limit unknown" not in result["note"]
    # `agy usage` carries no plan, so the plan is read over HTTPS with the token the CLI just wrote, never the lapsed one.
    assert rpcs == [("RENEWED-TOKEN-ABC", "loadCodeAssist")]
    assert result["account"]["email"] == "user@example.com" and result["account"]["plan"] == "free-tier"
    assert "SECRET-TOKEN-XYZ" not in json.dumps(result) and "RENEWED-TOKEN-ABC" not in json.dumps(result)


def test_a_live_token_never_runs_the_cli():
    ran = []

    def call(token, method):
        return SUMMARY if method != "loadCodeAssist" else ACCOUNT["loadCodeAssist"]
    quota["agy_quota"](NOW, login=("tok", False), call=call, run=lambda *a: ran.append(a))
    assert ran == []


def test_the_cli_runs_at_most_once_per_interval():
    quota["reset_cli_gate"]()
    assert quota["cli_allowed"](1000.0)
    assert not quota["cli_allowed"](1000.0 + quota["CLI_EVERY_S"] - 1), "not twice inside the interval"
    assert quota["cli_allowed"](1000.0 + quota["CLI_EVERY_S"])


def test_a_held_back_cli_run_is_said_not_blamed_on_the_token():
    ran = []
    LIVE["LAST_CLI_RUN"] = NOW  # another card's read just ran it
    result = quota["agy_quota"](NOW, login=("SECRET-TOKEN-XYZ", True), run=lambda *a: ran.append(a))
    assert ran == [] and result["error"] == ("agy access token expired; the `agy` CLI renews it on its next use"
                                             " (agy usage not run again: at most once per 5 minutes)")


def test_run_finds_agy_on_path_or_says_so_without_spawning(monkeypatch):
    import subprocess
    monkeypatch.setattr(quota["shutil"], "which", lambda name: None)
    assert quota["run"](["agy", "usage", "--json"], "/") is None, "not installed: None, and nothing is spawned"
    spawned = []
    monkeypatch.setattr(quota["shutil"], "which", lambda name: "/opt/agy/bin/agy")
    monkeypatch.setattr(subprocess, "run", lambda argv, **kw: spawned.append((argv, kw)) or
                        subprocess.CompletedProcess(argv, 0, stdout='{"status":"SUCCESS"}', stderr=""))
    assert quota["run"](["agy", "usage", "--json"], "/empty/dir") == '{"status":"SUCCESS"}'
    assert spawned == [(["/opt/agy/bin/agy", "usage", "--json"], {"cwd": "/empty/dir", "capture_output": True,
                        "text": True, "timeout": quota["CLI_TIMEOUT"], "stdin": subprocess.DEVNULL, "check": False})]


def test_a_failed_cli_run_is_an_unknown_with_no_secret(monkeypatch):
    monkeypatch.setenv("HOME", "/nonexistent-home-for-test")  # no token file: no real account is read
    def run(argv, cwd):
        raise OSError("cannot run agy at /home/x/y: SECRET-TOKEN-XYZ")
    result = quota["agy_quota"](NOW, login=("SECRET-TOKEN-XYZ", True), run=run)
    # An exception's own text never reaches the card (it can hold a path or a credential): only its kind.
    assert result["error"] == "agy access token expired; the `agy` CLI renews it on its next use (agy usage: OSError)"
    assert "windows" not in result, "a failed read is unknown: no windows key, never an empty list that could read as zero"
    assert "SECRET-TOKEN-XYZ" not in json.dumps(result) and "/home/x" not in json.dumps(result)


def test_the_cli_s_own_message_is_shown(monkeypatch):
    monkeypatch.setenv("HOME", "/nonexistent-home-for-test")
    # The CLI's structured error is its user-facing sentence, so it is shown (truncated), unlike an exception's text.
    def refused(argv, cwd):
        return json.dumps({"status": "ERROR", "error_message": "You are not signed in. Run `agy login`."})
    result = quota["agy_quota"](NOW, login=("SECRET-TOKEN-XYZ", True), run=refused)
    assert result["error"] == ("agy access token expired; the `agy` CLI renews it on its next use"
                               " (agy usage: You are not signed in. Run `agy login`.)")
    assert "SECRET-TOKEN-XYZ" not in json.dumps(result)


def test_a_cli_error_message_holding_the_token_is_dropped():
    def leaky(argv, cwd):
        return json.dumps({"status": "ERROR", "error_message": "bad token SECRET-TOKEN-XYZ"})
    result = quota["agy_quota"](NOW, login=("SECRET-TOKEN-XYZ", True), run=leaky)
    assert "SECRET-TOKEN-XYZ" not in json.dumps(result) and "<token>" in result["error"]


def test_a_token_straddling_the_message_cut_is_still_scrubbed():
    # Scrub first, shorten second: cutting at 160 could otherwise leave half the token in the card.
    token = "TOKEN-" + "x" * 40
    filler = "z" * 140  # the token begins at 140, so the old 160 cut would have kept "TOKEN-xxxxxxxxxxxxxxxxxx"
    def leaky(argv, cwd):
        return json.dumps({"status": "ERROR", "error_message": filler + token + " rejected"})
    result = quota["agy_quota"](NOW, login=(token, True), run=leaky)
    text = json.dumps(result)
    assert token not in text and "TOKEN-" not in text and "xxxxxxxxxx" not in text


def test_no_cli_installed_is_said():
    assert quota["cli_quota"](NOW, run=lambda argv, cwd: None)["error"] == "agy usage: agy not found on PATH"


# The dashboard's own fan-out, with every vendor reader stubbed: the account must reach the state a client reads.
# `run_path` hands back a COPY of a script's globals, while its functions read the live one, so a reader is
# stubbed through the function's own `__globals__`; patching the returned dict silently runs the real reader
# against this machine's logins.
def test_the_dashboard_passes_the_account_through_its_quota_fanout():
    ui = runpy.run_path(str(Path(__file__).parents[1] / "scripts/account_ui.py"), run_name="account_ui")
    live = ui["Dashboard"].provider_quota.__globals__
    snapshot = {"source": "Antigravity Cloud Code quota (agy login)", "at": NOW, "windows": [], "note": "n",
                "account": {"email": "user@example.com", "plan": "free-tier", "plan_name": "Antigravity",
                            "upgrade_to": "Google AI Pro", "workspace": False}}
    real = {name: live[name] for name in ("agy_quota", "codex_quota", "kimi_quota", "zai_quota", "minimax_quota",
                                          "grok_quota", "cursor_quota", "cursor_backend_token")}
    try:
        live["agy_quota"] = lambda: snapshot
        for name in real.keys() - {"agy_quota"}:
            live[name] = lambda **_: None
        board = ui["Dashboard"].__new__(ui["Dashboard"])
        board.cache, board.providers = {}, dict
        quotas = board.provider_quota()
    finally:
        live.update(real)
    assert quotas["agy"] == snapshot and quotas["agy-api"] == snapshot, "both agy backends show the one account"
    assert quotas["codex"] is None and quotas["kimi"] is None, "every other reader was the stub"
    assert json.loads(json.dumps(quotas))["agy"]["account"]["email"] == "user@example.com", "it survives the wire format"
