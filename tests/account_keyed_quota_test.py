"""Z.ai and MiniMax coding-plan quota: vendor replies become remaining-aware windows; failures stay unknown."""

import json
import runpy
import urllib.error
from pathlib import Path

quota = runpy.run_path(str(Path(__file__).parents[1] / "scripts/account_keyed_quota.py"), run_name="account_keyed_quota")
NOW = 1_796_824_712

# Shapes recorded live on 2026-12-09 (identifiers dropped).
ZAI = {"code": 200, "msg": "Operation successful", "success": True, "data": {"level": "max", "limits": [
    {"type": "TIME_LIMIT", "unit": 5, "number": 1, "usage": 4000, "currentValue": 11, "remaining": 3989,
     "percentage": 1, "nextResetTime": 1797951934984, "usageDetails": [{"modelCode": "web-reader", "usage": 11}]},
    {"type": "TOKENS_LIMIT", "unit": 3, "number": 5, "percentage": 8, "nextResetTime": 1796830424087}]}}
MINIMAX = {"base_resp": {"status_code": 0, "status_msg": "success"}, "model_remains": [
    {"model_name": "general", "start_time": 1796810400000, "end_time": 1796828400000,
     "current_interval_total_count": 0, "current_interval_usage_count": 0, "current_interval_remaining_percent": 0,
     "weekly_start_time": 1796601600000, "weekly_end_time": 1797206400000, "current_weekly_remaining_percent": 100},
    {"model_name": "video", "start_time": 1796774400000, "end_time": 1796860800000,
     "current_interval_remaining_percent": 100}]}


def test_zai_reply_becomes_token_and_tool_windows():
    q = quota["zai_quota"](NOW, key="toy", call=lambda endpoint, key: ZAI)
    assert q["at"] == NOW and q["note"] == "max plan"
    assert q["windows"] == [
        {"label": "MCP tools 1 month", "used": 11, "limit": 4000, "unit": "calls", "resets_at": "2026-12-22T15:05:34.984000+00:00"},
        {"label": "Tokens 5h", "used": 8.0, "limit": 100, "unit": "%", "resets_at": "2026-12-09T15:33:44.087000+00:00"},
    ]


def test_minimax_remaining_percent_becomes_used_and_keeps_zero_left():
    q = quota["minimax_quota"](NOW, key="toy", call=lambda endpoint, key: MINIMAX)
    assert [(w["label"], w["used"], w["resets_at"]) for w in q["windows"]] == [
        ("5h", 100.0, "2026-12-09T15:00:00+00:00"), ("Weekly", 0.0, "2026-12-14T00:00:00+00:00"),
        ("video 24h", 0.0, "2026-12-10T00:00:00+00:00")]


def test_unsuccessful_replies_are_errors_not_empty_meters():
    assert quota["zai_quota"](NOW, key="toy", call=lambda *_: {"success": False, "code": 401}) == {"error": "Z.ai quota: ValueError"}
    assert quota["minimax_quota"](NOW, key="toy", call=lambda *_: {"base_resp": {"status_code": 1004}}) == {
        "error": "MiniMax quota: ValueError"}


def test_vendor_failure_is_isolated_and_never_leaks_the_key():
    def refuse(endpoint, key):
        raise urllib.error.HTTPError(endpoint, 401, f"bad {key}", {}, None)
    for read, name in ((quota["zai_quota"], "Z.ai"), (quota["minimax_quota"], "MiniMax")):
        q = read(NOW, key="secret-key", call=refuse)
        assert q == {"error": f"{name} quota HTTP 401"} and "secret" not in json.dumps(q)


def test_no_key_is_unknown(tmp_path, monkeypatch):
    monkeypatch.setenv("CCP_CONFIG_DIR", str(tmp_path))
    assert quota["zai_quota"](NOW) is None and quota["minimax_quota"](NOW) is None
    (tmp_path / "zai").mkdir()
    (tmp_path / "zai" / "api_key").write_text(" toy-key\n")
    assert quota["read_key"]("zai") == "toy-key"
