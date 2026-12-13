"""Grok Build quota: the CLI's Cursor login, `grok usage` terms, and unknown vs error."""

import json
import runpy
import urllib.error
from pathlib import Path

quota = runpy.run_path(str(Path(__file__).parents[1] / "scripts/account_grok_quota.py"), run_name="account_grok_quota")
NOW = 1_800_000_000.0

# Shapes captured from `grok usage --json` on grok 2.0.15 (2026-12-11), model list trimmed.
USAGE = {"billingCycleStart": "1795030389000", "billingCycleEnd": "1797708789000",
         "planUsage": {"includedSpend": 2000, "remaining": 0, "limit": 2000, "autoPercentUsed": 3.8644,
                       "apiPercentUsed": 100, "totalPercentUsed": 12.8909},
         "spendLimitUsage": {"limitType": "user"}, "displayMessage": "You've hit your usage limit"}
PLAN = {"planInfo": {"planName": "Pro"}}


def replies(token, rpc):
    assert token == "toy"
    return {"GetCurrentPeriodUsage": USAGE, "GetPlanInfo": PLAN, "GetHardLimit": {}}[rpc]


def test_monthly_window_is_grok_usage_headline():
    q = quota["grok_quota"](NOW, token="toy", call=replies)
    assert q["windows"] == [{"label": "Monthly", "used": 12.8909, "limit": 100, "unit": "%",
                             "resets_at": "2026-12-19T19:33:09+00:00"}]
    assert q["at"] == NOW and q["note"].startswith("Pro plan")


def test_pay_as_you_go_window_when_enabled():
    usage = dict(USAGE, spendLimitUsage={"individualUsed": 250, "individualLimit": 5000})
    q = quota["grok_quota"](NOW, token="toy", call=lambda t, rpc: usage if rpc == "GetCurrentPeriodUsage" else PLAN)
    assert q["windows"][1] == {"label": "Pay as you go", "used": 2.5, "limit": 50.0, "unit": "USD",
                               "resets_at": "2026-12-19T19:33:09+00:00"}


def test_a_limit_cursor_leaves_out_is_no_window_not_an_error():
    """Live Premium reply of 2026-12-13: no limit in it, so no Monthly window; the card used to raise on None."""
    usage = {"billingCycleEnd": "1797708789000", "planUsage": {"autoPercentUsed": 9.12, "totalPercentUsed": 9.12}}
    assert quota["grok_quota"](NOW, token="toy", call=lambda t, rpc: usage)["windows"] == []


def test_no_plan_limit_is_unknown_not_zero():
    usage = {"billingCycleEnd": "1797708789000", "planUsage": {"limit": 0}}
    assert quota["grok_quota"](NOW, token="toy", call=lambda t, rpc: usage)["windows"] == []


def test_no_login_is_unknown_not_zero(tmp_path, monkeypatch):
    monkeypatch.setenv("GROK_HOME", str(tmp_path))
    assert quota["grok_quota"](NOW, call=lambda *a: 1 / 0) is None
    (tmp_path / "auth.json").write_text(json.dumps({"cursor::session": {"refresh_token": "toy"}}))
    assert quota["read_token"]() is None
    (tmp_path / "auth.json").write_text(json.dumps({"cursor::session": {"key": " toy "}}))
    assert quota["read_token"]() == "toy"


def test_failures_are_sanitized():
    def refuse(token, rpc):
        raise urllib.error.HTTPError("u", 401, "secret toy", {}, None)

    def broken(token, rpc):
        raise ValueError("toy leaked")

    assert quota["grok_quota"](NOW, token="toy", call=refuse) == {"error": "Grok usage HTTP 401"}
    result = quota["grok_quota"](NOW, token="toy", call=broken)
    assert result == {"error": "Grok usage: ValueError"} and "toy" not in json.dumps(result)
