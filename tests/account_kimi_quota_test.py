"""Moonshot balance is credit, never a token quota or percentage."""

import json
import runpy
import urllib.error
from pathlib import Path

import pytest

MODULE = Path(__file__).parents[1] / "scripts/account_kimi_quota.py"


def reader():
    return runpy.run_path(str(MODULE), run_name="account_kimi_quota")


@pytest.mark.parametrize("amount", [0, 24.99967])
def test_balance_preserves_zero_without_inventing_limits(amount):
    q = reader()["kimi_quota"](base_url="https://api.moonshot.ai/v1", login="toy", coding_login="", now=123,
        call=lambda token, endpoint: {"code": 0, "status": True, "data": {
            "available_balance": amount, "voucher_balance": 4.99984, "cash_balance": 19.99983}})
    assert q["state"] == "available" and q["at"] == 123
    assert q["balances"]["available"] == amount
    assert q["currency"] == "credits" and q["windows"] == []
    assert not {"percent", "used", "limit", "tokens"} & q.keys()


@pytest.mark.parametrize("data", [{}, {"available_balance": None}, {"available_balance": True},
                                   {"available_balance": float("nan")}])
def test_missing_or_invalid_balance_is_not_zero(data):
    q = reader()["kimi_quota"](base_url="https://api.moonshot.ai/v1", login="toy", coding_login="",
                              call=lambda *_: {"code": 0, "status": True, "data": data})
    assert q["state"] == "unavailable" and "balances" not in q


def test_coding_endpoint_never_receives_open_platform_request():
    def forbidden(*_):
        pytest.fail("the Moonshot balance call needs the Moonshot endpoint")
    q = reader()["kimi_quota"](base_url="https://api.kimi.com/coding/v1", login="toy", coding_login="", call=forbidden)
    assert q["state"] == "unavailable"


def test_auth_failure_never_leaks_vendor_or_token():
    def fail(*_):
        raise urllib.error.HTTPError("https://example.test", 401, "secret-vendor-text", {}, None)
    q = reader()["kimi_quota"](base_url="https://api.moonshot.ai/v1", login="secret-token", coding_login="", call=fail)
    assert q["state"] == "error" and "401" in q["error"]
    assert "secret" not in json.dumps(q)


def test_access_store_is_read_only_and_matches_router_paths(tmp_path, monkeypatch):
    monkeypatch.setenv("CCP_CONFIG_DIR", str(tmp_path))
    path = tmp_path / "kimi" / "auth.json"
    path.parent.mkdir()
    original = json.dumps({"access": "toy-access", "refresh": "must-not-use", "expires": 0})
    path.write_text(original)
    assert reader()["read_login"]() == "toy-access"
    assert path.read_text() == original


def test_moonshot_api_key_wins_over_the_kimi_login(tmp_path, monkeypatch):
    monkeypatch.setenv("CCP_CONFIG_DIR", str(tmp_path))
    (tmp_path / "kimi").mkdir()
    (tmp_path / "kimi" / "auth.json").write_text(json.dumps({"access": "toy-login"}))
    (tmp_path / "kimi" / "api_key").write_text("toy-key\n")
    assert reader()["read_login"]() == "toy-key"


CODING = {"limits": [{"window": {"duration": 300, "timeUnit": "TIME_UNIT_MINUTE"},
                      "detail": {"limit": "100", "remaining": "100", "resetTime": "2026-12-09T15:59:27Z"}}],
          "usages": {"limit_5h": {"used_ratio": 0, "reset_time": "2026-12-09T15:59:26Z"},
                     "limit_month_total": {"used_ratio": 1, "reset_time": "2026-12-22T00:00:00Z"}}}


def test_coding_usages_become_windows_beside_the_credit():
    def call(token, endpoint):
        if endpoint.endswith("/usages"):
            assert token == "toy-login"
            return CODING
        return {"code": 0, "status": True, "data": {"available_balance": 3}}
    q = reader()["kimi_quota"](base_url="https://api.moonshot.ai/v1", login="toy-key", coding_login="toy-login", call=call)
    assert q["windows"] == [
        {"label": "5h", "used": 0, "limit": 100, "unit": "%", "resets_at": "2026-12-09T15:59:26Z"},
        {"label": "Monthly", "used": 100, "limit": 100, "unit": "%", "resets_at": "2026-12-22T00:00:00Z"}]
    assert q["balances"]["available"] == 3 and "Kimi Coding usages API" in q["source"]


def test_coding_usages_failure_leaves_the_credit_and_says_so():
    def call(token, endpoint):
        if endpoint.endswith("/usages"):
            raise urllib.error.HTTPError(endpoint, 401, "secret-vendor-text", {}, None)
        return {"code": 0, "status": True, "data": {"available_balance": 3}}
    q = reader()["kimi_quota"](base_url="https://api.moonshot.ai/v1", login="toy-key", coding_login="secret-login", call=call)
    assert q["windows"] == [] and q["balances"]["available"] == 3 and "Coding plan usage unreadable" in q["note"]
    assert "secret" not in json.dumps(q)
