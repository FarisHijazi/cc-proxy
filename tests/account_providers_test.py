"""Provider cards' recorded usage: per-backend counts and tokens from the traffic database."""

import json
import runpy
import sqlite3
import sys
import zlib
from pathlib import Path

import pytest

providers = runpy.run_path(str(Path(__file__).parents[1] / "scripts/account_providers.py"), run_name="account_providers")
NOW = 1_800_000_000.0
MESSAGES = "https://api.anthropic.com/v1/messages?beta=true"


def sse(*events):
    return zlib.compress("".join(f"event: x\ndata: {json.dumps(e)}\n\n" for e in events).encode())


def database(rows):
    db = sqlite3.connect(":memory:")
    db.execute("CREATE TABLE flows (started REAL, served_by TEXT, model TEXT, status INTEGER, response_body BLOB, url TEXT)")
    db.executemany("INSERT INTO flows VALUES (?,?,?,?,?,?)", [(*row, MESSAGES)[:6] for row in rows])
    db.commit()
    return db


STREAMED = sse(
    {"type": "message_start", "message": {"usage": {"input_tokens": 100, "output_tokens": 0}}},
    {"type": "message_delta", "usage": {"input_tokens": 40, "cache_read_input_tokens": 60, "output_tokens": 7}},
)


def test_sse_usage_takes_the_final_delta_over_message_start():
    assert providers["reply_tokens"](STREAMED) == {"input": 40, "cache_read": 60, "output": 7, "cache_write": 0, "cache_write_1h": 0}


def test_plain_json_reply_and_reply_without_usage():
    body = zlib.compress(json.dumps({"usage": {"input_tokens": 3, "output_tokens": 2}}).encode())
    assert providers["reply_tokens"](body) == {"input": 3, "cache_read": 0, "output": 2, "cache_write": 0, "cache_write_1h": 0}
    assert providers["reply_tokens"](zlib.compress(b"upstream error")) is None
    assert providers["reply_tokens"](None) is None


def test_structured_refusal_from_compressed_sse_exposes_only_reason_and_category():
    body = sse(
        {"type": "message_start", "message": {"usage": {"input_tokens": 3}}},
        {"type": "message_delta", "delta": {
            "stop_reason": "refusal", "stop_sequence": None,
            "stop_details": {"type": "refusal", "category": "general_harms", "explanation": "private explanation"},
            "safeguard_results": [{"private": "details"}]},
         "usage": {"output_tokens": 0}},
    )
    found = providers["reply_stop"](body)
    assert found == {"stop_reason": "refusal", "refusal_category": "general_harms"}
    assert "private" not in json.dumps(found)


def test_structured_refusal_from_plain_json():
    body = json.dumps({"type": "message", "stop_reason": "refusal",
                       "stop_details": {"category": "cyber", "explanation": "not returned"}}).encode()
    assert providers["reply_stop"](body) == {"stop_reason": "refusal", "refusal_category": "cyber"}


def test_normal_stop_reasons_never_acquire_a_refusal_category():
    for reason in ("end_turn", "tool_use"):
        body = zlib.compress(json.dumps({"stop_reason": reason, "stop_details": {"category": "general_harms"}}).encode())
        assert providers["reply_stop"](body) == {"stop_reason": reason, "refusal_category": None}


def test_stop_reason_is_unknown_for_malformed_or_absent_metadata():
    assert providers["reply_stop"](b"not json or zlib") is None
    assert providers["reply_stop"](zlib.compress(b'{"usage": {"output_tokens": 0}}')) is None
    assert providers["reply_stop"](None) is None
    assert providers["reply_stop"](zlib.compress(b'{"stop_reason": "refusal", "stop_details": null}')) == {
        "stop_reason": "refusal", "refusal_category": None}


def test_counts_each_backend_in_the_window_and_skips_claude_accounts():
    db = database([
        (NOW - 60, "codex/gpt-6.1-sol", "claude-opus-5", 200, STREAMED),
        (NOW - 120, "codex/gpt-6.1-luna", "gpt-6.1-luna", 429, None),
        (NOW - 30, "user@example.com/claude-opus-5", "claude-opus-5", 200, STREAMED),
        (NOW - 90, "gemini/gemini-3-pro", "gemini-3-pro", 200, STREAMED),
        (NOW - 25 * 3600, "cursor-cli/cursor-cli:auto", "cursor-cli:auto", 200, STREAMED),
    ])
    usage = providers["provider_usage"](db, now=NOW)
    codex, gemini, cursor_cli = (usage["providers"][n] for n in ("codex", "gemini", "cursor-cli"))
    assert usage["source"] == "traffic database" and usage["hours"] == 24 and usage["at"] == NOW
    assert "user@example.com" not in usage["providers"]
    assert (codex["requests"], codex["errors"], codex["last_model"], codex["last_status"]) == (2, 1, "gpt-6.1-sol", 200)
    assert codex["tokens"] == {"input": 40, "cache_read": 60, "output": 7} and codex["tokens_reported"] == 1
    assert gemini["requests"] == 1 and gemini["tokens_reported"] == 1
    assert cursor_cli["requests"] == 0 and cursor_cli["last_at"] is None
    assert not usage["tokens_capped"]


def test_untagged_rows_are_classified_by_the_requested_model():
    db = database([
        (NOW - 10, None, "cursor-cli:claude-4.6-opus", 200, STREAMED),
        (NOW - 20, None, "cursor-cli-agent:gpt-6", 500, None),
        (NOW - 30, None, "cursor-agent", 200, None),
        (NOW - 40, None, "cursor:claude-4.6-opus-high-thinking", 200, None),
        (NOW - 50, None, "gemini-3-pro[1m]", 200, STREAMED),
        (NOW - 60, None, "kimi-k3", 200, None),
        (NOW - 70, None, "grok-4.5", 200, None),
        (NOW - 75, None, "glm-4.6", 200, None),
        (NOW - 76, None, "MiniMax-M4", 200, None),
        (NOW - 77, None, "minimax-m3[1m]", 200, None),
        (NOW - 80, None, "claude-opus-5", 400, None),
        (NOW - 90, None, "opus", 200, None),
        (NOW - 95, None, "made-up-model", 400, None),
        (NOW - 96, None, "agy:claude-sonnet-4-6", 200, STREAMED),
        (NOW - 97, None, "agy-agent", 200, None),
        (NOW - 98, None, "agy-api:gemini-4-neon-high", 200, STREAMED),
        (NOW - 99, None, "agy-api", 200, None),
        (NOW - 100, "agy-api/agy-api:gemini-4-neon-high", "x", 200, None),
        (NOW - 5, None, "gemini-3-pro", 200, None, "https://api.anthropic.com/v1/messages/count_tokens?beta=true"),
        (NOW - 1, "gemini/gemini-3-flash", "claude-sonnet-5", 200, None),
    ])
    found = providers["provider_usage"](db, now=NOW)["providers"]
    assert {name: card["requests"] for name, card in found.items()} == {
        "codex": 0, "cursor-cli": 2, "agy": 2, "agy-api": 3, "cursor": 2, "gemini": 2, "kimi": 1, "grok": 1, "zai": 1,
        "minimax": 2, "deepseek": 0, "local": 0}
    assert found["agy"]["last_model"] == "agy:claude-sonnet-4-6", "agy's claude ids are not Claude's"
    assert found["agy-api"]["last_model"] == "agy-api:gemini-4-neon-high", "agy-api rows are never agy's, nor agy's agy-api's"
    assert found["cursor-cli"]["errors"] == 1 and found["cursor-cli"]["last_model"] == "cursor-cli:claude-4.6-opus"
    assert found["gemini"]["last_model"] == "gemini-3-flash", "the router's served_by wins over the requested id"
    assert found["gemini"]["tokens_reported"] == 1


def test_an_unreadable_body_skips_its_tokens_only():
    db = database([(NOW - 1, "codex/m", "m", 200, b"not zlib"), (NOW - 2, "codex/m", "m", 200, STREAMED)])
    codex = providers["provider_usage"](db, now=NOW)["providers"]["codex"]
    assert codex["requests"] == 2 and codex["tokens_reported"] == 1


def test_token_decoding_is_capped_but_counts_cover_the_window():
    db = database([(NOW - i, "codex/m", "m", 200, STREAMED) for i in range(1, 6)])
    usage = providers["provider_usage"](db, now=NOW, limit=2)
    assert usage["providers"]["codex"]["requests"] == 5
    assert usage["providers"]["codex"]["tokens_reported"] == 2 and usage["tokens_capped"]


def test_no_database_is_unknown_not_zero():
    assert providers["provider_usage"](None) is None


def test_dashboard_reads_the_configured_traffic_database(tmp_path):
    ui = runpy.run_path(str(Path(__file__).parents[1] / "scripts/account_ui.py"), run_name="account_ui")
    path = tmp_path / "traffic.db"
    database([(1.0, "codex/m", "m", 200, None)]).execute(f"VACUUM INTO '{path}'")
    board = ui["Dashboard"].__new__(ui["Dashboard"])
    board.cache = {}
    usage = board.recorded_provider_usage({"traffic_db": str(path)})
    assert usage["providers"]["codex"]["requests"] == 0, "a call outside the window is not counted"
    assert board.recorded_provider_usage({}) is usage, "cached for the refresh interval"
    board.cache = {}
    assert board.recorded_provider_usage({}) is None, "no traffic database is unknown"


CURSOR = {"source": "cursor DashboardService (cursor-agent login)", "at": NOW, "plan": "Pro", "period_start": NOW - 9 * 86400,
          "resets_at": NOW + 21 * 86400, "message": None,
          "included": {"used_cents": 1825, "limit_cents": 2000, "remaining_cents": 175, "spend_percent": 91.25,
                       "total_percent": 3.69, "auto_percent": 0.51, "api_percent": 35.42},
          "on_demand": {"enabled": False, "used_cents": 0, "limit_cents": None}}


def test_cursor_snapshot_becomes_a_dollar_window_with_its_source():
    card = providers["cursor_card_quota"](CURSOR)
    assert card["source"] == CURSOR["source"] and card["at"] == NOW
    assert card["windows"] == [
        {"label": "Included", "used": 18.25, "limit": 20.0, "unit": "USD", "resets_at": "2027-02-05T08:00:00+00:00"},
        {"label": "API", "used": 35.42, "limit": 100, "unit": "%", "resets_at": None},
        {"label": "Auto", "used": 0.51, "limit": 100, "unit": "%", "resets_at": None},
    ]
    assert "Pro plan" in card["note"] and "/usage total 4%" in card["note"] and "on-demand usage off" in card["note"]


def test_cursor_on_demand_without_a_cap_has_no_limit():
    snapshot = dict(CURSOR, included=None, on_demand={"enabled": True, "used_cents": 250, "limit_cents": None})
    assert providers["cursor_card_quota"](snapshot)["windows"][0] == {
        "label": "On-demand", "used": 2.5, "limit": None, "unit": "USD", "resets_at": "2027-02-05T08:00:00+00:00"}


def test_cursor_bucket_left_out_of_the_reply_is_not_shown_as_zero():
    included = {"used_cents": None, "limit_cents": None, "total_percent": 9.12, "auto_percent": 9.12, "api_percent": None}
    card = providers["cursor_card_quota"](dict(CURSOR, included=included))
    assert card["windows"] == [
        {"label": "Included", "used": None, "limit": None, "unit": "USD", "resets_at": "2027-02-05T08:00:00+00:00"},
        {"label": "Auto", "used": 9.12, "limit": 100, "unit": "%", "resets_at": None},
    ]
    assert "third-party models" in card["note"]


def test_cursor_unknown_and_errors_pass_through():
    assert providers["cursor_card_quota"](None) is None
    assert providers["cursor_card_quota"]({"error": "GetCurrentPeriodUsage HTTP 401"}) == {"error": "GetCurrentPeriodUsage HTTP 401"}


def test_dashboard_caches_the_cursor_read_on_the_cli_card_only():
    ui = runpy.run_path(str(Path(__file__).parents[1] / "scripts/account_ui.py"), run_name="account_ui")
    calls = []
    board = ui["Dashboard"].__new__(ui["Dashboard"])
    board.cache = {}
    board.provider_quota.__func__.__globals__["cursor_quota"] = lambda: calls.append(1) or CURSOR
    board.provider_quota.__func__.__globals__["codex_quota"] = lambda: None
    board.provider_quota.__func__.__globals__["agy_quota"] = lambda path=None: None
    for name in ("zai_quota", "minimax_quota", "grok_quota", "cursor_backend_token"):
        board.provider_quota.__func__.__globals__[name] = lambda: None
    first = board.provider_quota()
    assert sorted(first) == ["agy", "agy-api", "codex", "cursor-cli", "grok", "kimi", "minimax", "zai"] and first["codex"] is None and first["agy"] is None
    assert first["agy-api"] is None, "each agy card is read for its own backend's session (the same file unless agy-api is pointed elsewhere)"
    assert first["cursor-cli"]["windows"][0]["used"] == 18.25
    assert board.provider_quota() is first and calls == [1]


def test_malformed_cursor_fields_are_isolated_and_cached():
    ui = runpy.run_path(str(Path(__file__).parents[1] / "scripts/account_ui.py"), run_name="account_ui")
    board = ui["Dashboard"].__new__(ui["Dashboard"])
    board.cache = {}
    calls = []
    bad = {**CURSOR, "included": {**CURSOR["included"], "total_percent": "private-value"}}
    board.provider_quota.__func__.__globals__["cursor_quota"] = lambda: calls.append(1) or bad
    board.provider_quota.__func__.__globals__["codex_quota"] = lambda: 1 / 0
    board.provider_quota.__func__.__globals__["agy_quota"] = lambda path=None: None
    for name in ("zai_quota", "minimax_quota", "grok_quota", "cursor_backend_token"):
        board.provider_quota.__func__.__globals__[name] = lambda: None
    first = board.provider_quota()
    assert first["kimi"]["state"] == "unavailable"
    assert {k: v for k, v in first.items() if k != "kimi"} == {"agy": None, "agy-api": None, "codex": {"error": "codex quota: ZeroDivisionError"},
                     "cursor-cli": {"error": "cursor-cli quota: ValueError"}, "zai": None, "minimax": None,
                     "grok": None}
    assert "private-value" not in json.dumps(first)
    assert board.provider_quota() is first and calls == [1]


def test_every_kimi_public_alias_is_attributed_without_served_by():
    ids = ["kimi-for-coding", "kimi-for-coding-highspeed", "kimi-k3", "kimi-k3-256k",
           "kimi-k3.1-pro", "kimi-k3.1-pro-highspeed", "k3", "k3-256k", "k3.1-pro", "k3.1-pro-highspeed"]
    db = database([(NOW - i, None, model + "[1m]", 200, STREAMED) for i, model in enumerate(ids)])
    assert providers["provider_usage"](db, now=NOW, catalog={"kimi": {"models": ids}})["providers"]["kimi"]["requests"] == len(ids)


def test_kimi_balance_uses_router_endpoint_and_cache_invalidates_on_endpoint_switch():
    ui = runpy.run_path(str(Path(__file__).parents[1] / "scripts/account_ui.py"), run_name="account_ui")
    board = ui["Dashboard"].__new__(ui["Dashboard"])
    board.cache = {}
    base, calls = [None], []
    board.providers = lambda: {"catalog": {"kimi": {"balance_base_url": base[0]}}}
    board.provider_quota.__func__.__globals__.update(
        codex_quota=lambda: None, cursor_quota=lambda: None,
        kimi_quota=lambda base_url: calls.append(base_url) or {"state": "available" if base_url else "unavailable"})
    first = board.provider_quota()
    assert first["kimi"]["state"] == "unavailable"
    assert board.provider_quota() is first and calls == [None]
    base[0] = "https://api.moonshot.ai/v1"
    assert board.provider_quota()["kimi"]["state"] == "available"
    assert calls == [None, base[0]]


def test_catalogue_new_aliases_are_attributed_without_code_changes():
    db = database([(NOW - 1, None, "future-native-id", 200, STREAMED),
                   (NOW - 2, "codex/gpt-6.1-sol", "future-native-id", 200, STREAMED)])
    usage = providers["provider_usage"](db, now=NOW, catalog={"kimi": {"models": ["future-native-id"]}})
    assert usage["providers"]["kimi"]["requests"] == 1
    assert usage["providers"]["codex"]["requests"] == 1


def test_cursor_api_card_follows_the_login_its_backend_uses():
    ui = runpy.run_path(str(Path(__file__).parents[1] / "scripts/account_ui.py"), run_name="account_ui")
    tokens = []
    g = ui["Dashboard"].provider_quota.__globals__
    g.update(codex_quota=lambda: None, agy_quota=lambda: None, zai_quota=lambda: None, minimax_quota=lambda: None,
             cursor_quota=lambda token=None: tokens.append(token) or CURSOR)
    for source, expected in (("cursor-agent", [None]), ("proxy", [None, "toy-own"])):
        board = ui["Dashboard"].__new__(ui["Dashboard"])
        board.cache, tokens[:] = {}, []
        g["cursor_backend_token"] = lambda source=source: ("toy-own", source)
        q = board.provider_quota()
        assert sorted(tokens, key=str) == expected
        assert q["cursor"]["windows"][0]["used"] == 18.25
        if source == "cursor-agent":
            assert q["cursor"] is q["cursor-cli"], "a borrowed login is one budget, read once"


def test_cursor_backend_token_prefers_the_proxy_login_over_cursor_agent(tmp_path, monkeypatch):
    cq = runpy.run_path(str(Path(__file__).parents[1] / "scripts/account_cursor_quota.py"), run_name="account_cursor_quota")
    for name in ("CCP_CURSOR_AUTH_TOKEN", "CURSOR_AUTH_TOKEN"):
        monkeypatch.delenv(name, raising=False)
    monkeypatch.setenv("HOME", str(tmp_path))
    monkeypatch.setenv("XDG_CONFIG_HOME", str(tmp_path / "xdg"))
    monkeypatch.setenv("CCP_CONFIG_DIR", str(tmp_path / "ccp"))
    if sys.platform == "darwin":
        pytest.skip("macOS reads the Keychain")
    assert cq["backend_token"]() is None
    (tmp_path / "xdg" / "cursor").mkdir(parents=True)
    (tmp_path / "xdg" / "cursor" / "auth.json").write_text(json.dumps({"accessToken": "toy-agent"}))
    assert cq["backend_token"]() == ("toy-agent", "cursor-agent")
    (tmp_path / "ccp" / "cursor").mkdir(parents=True)
    (tmp_path / "ccp" / "cursor" / "auth.json").write_text(json.dumps({"accessToken": "toy-own"}))
    assert cq["backend_token"]() == ("toy-own", "proxy")
    monkeypatch.setenv("CURSOR_AUTH_TOKEN", "toy-env")
    assert cq["backend_token"]() == ("toy-env", "env")
