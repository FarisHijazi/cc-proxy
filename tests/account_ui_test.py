"""The dashboard's settings writes: validated, atomic, and kept to the keys it owns."""

import io
import json
import runpy
import sqlite3
import threading
import time
import zlib
from concurrent.futures import ThreadPoolExecutor
from pathlib import Path

import pytest

ui = runpy.run_path(str(Path(__file__).parents[1] / "scripts/account_ui.py"), run_name="account_ui")


def dashboard(tmp_path):
    accounts = tmp_path / "accounts.json"
    accounts.write_text(json.dumps({"main": "a", "accounts": {"a": 1, "b": 2}, "renamed": {"old": "a"}}))
    board = ui["Dashboard"].__new__(ui["Dashboard"])
    board.accounts_file = accounts
    board.state = lambda progressive=False: json.loads(accounts.read_text())
    board.cache, board.state_jobs, board.state_lock = {}, {}, threading.Lock()
    return board, accounts


def test_progressive_state_returns_controls_before_spend_finishes_and_coalesces_reads(tmp_path):
    path = tmp_path / "accounts.json"
    path.write_text(json.dumps({"main": "a", "accounts": {}, "api_key_accounts": {
        "console": {"key": "fake", "preferred": True}}, "max_budget_usd": {"console": 180}, "disabled": []}))
    board = ui["Dashboard"].__new__(ui["Dashboard"])
    board.accounts_file, board.api_base = path, None
    board.proxy = ui["urlsplit"]("http://127.0.0.1:9")
    board.cache, board.state_jobs, board.state_lock = {}, {}, threading.Lock()
    board.state_pool = ThreadPoolExecutor(4)
    board.providers = lambda: {"reachable": True, "models": {}, "catalog": {}, "fallback_defaults": {"chains": {}}}
    board.provider_quota, board.recorded_provider_usage = dict, lambda cfg: None
    entered, release = threading.Event(), threading.Event()
    reads = []

    def slow_key(alias, cfg):
        reads.append(alias)
        entered.set()
        assert release.wait(5)
        return {"alias": alias, "kind": "api_key", "spend_usd": 12.5, "usage": {}}

    board.key_account = slow_key
    try:
        first = board.state(progressive=True)
        assert entered.wait(2)
        for _ in range(20):
            current = board.state(progressive=True)
            assert current["accounts"][0]["spend_usd"] is None
        card = first["accounts"][0]
        assert card["loading"] and first["max_budget_usd"] == {"console": 180} and card["preferred"]
        assert reads == ["console"], "polls must not queue duplicate monthly scans"
        cfg = json.loads(path.read_text())
        cfg["disabled"] = ["console"]
        cfg["api_key_accounts"]["console"]["preferred"] = False
        path.write_text(json.dumps(cfg))
        current = board.state(progressive=True)["accounts"][0]
        assert current["disabled"] and not current["preferred"], "config controls are never cached with usage"
        release.set()
        settled = board.state()["accounts"][0]
        assert not settled["loading"] and settled["spend_usd"] == 12.5
    finally:
        release.set()
        board.state_pool.shutdown()


def test_a_config_write_returns_before_slow_state_parts_settle(tmp_path):
    path = tmp_path / "accounts.json"
    path.write_text(json.dumps({"accounts": {"a": 1}, "disabled": []}))
    board = ui["Dashboard"].__new__(ui["Dashboard"])
    board.accounts_file, board.api_base = path, None
    board.proxy = ui["urlsplit"]("http://127.0.0.1:9")
    board.cache, board.state_jobs, board.state_lock = {}, {}, threading.Lock()
    board.state_pool = ThreadPoolExecutor(4)
    board.providers = lambda: {"reachable": True, "models": {}, "catalog": {}, "fallback_defaults": {"chains": {}}}
    board.provider_quota, board.recorded_provider_usage = dict, lambda cfg: None
    release = threading.Event()
    board.account = lambda alias, slot, cfg: release.wait(5) and {"alias": alias, "usage": {}}
    try:
        started = time.monotonic()
        saved = board.update({"disabled": ["a"]})
        assert time.monotonic() - started < 1, "a write must not wait for usage or monthly traffic reads"
        assert saved["accounts"][0]["disabled"] and ("account", "a") in map(eval, saved["pending"])
    finally:
        release.set()
        board.state_pool.shutdown()


def test_state_stream_sends_each_account_when_it_settles_not_after_the_slowest(tmp_path):
    path = tmp_path / "accounts.json"
    path.write_text(json.dumps({"accounts": {"slow": 1, "fast": 2}, "disabled": []}))
    board = ui["Dashboard"].__new__(ui["Dashboard"])
    board.accounts_file, board.api_base = path, None
    board.proxy = ui["urlsplit"]("http://127.0.0.1:9")
    board.cache, board.state_jobs, board.state_lock = {}, {}, threading.Lock()
    board.state_pool = ThreadPoolExecutor(8)
    board.providers = lambda: {"reachable": True, "models": {}, "catalog": {}, "fallback_defaults": {"chains": {}}}
    board.provider_quota, board.recorded_provider_usage = dict, lambda cfg: None
    fast_may_finish, slow_may_finish = threading.Event(), threading.Event()

    def account(alias, slot, cfg):
        assert (slow_may_finish if alias == "slow" else fast_may_finish).wait(5)
        return {"alias": alias, "usage": {"five_hour": {"utilization": 40 if alias == "fast" else 90}}}

    board.account = account
    cards = lambda state: {a["alias"]: a for a in state["accounts"]}
    try:
        stream = board.state_stream()
        first = cards(next(stream))
        assert first["slow"]["loading"] and first["fast"]["loading"], "every card is listed before any usage"
        assert first["slow"]["usage"] == {} and first["fast"]["usage"] == {}
        fast_may_finish.set()
        started = time.monotonic()
        state = next(stream)
        while cards(state)["fast"]["loading"]:
            state = next(stream)
        assert time.monotonic() - started < 2, "the fast card arrives while the slow one is still running"
        assert cards(state)["fast"]["usage"]["five_hour"]["utilization"] == 40
        assert cards(state)["slow"]["loading"] and "('account', 'slow')" in state["pending"]
        slow_may_finish.set()
        last = list(stream)[-1]
        assert not cards(last)["slow"]["loading"] and not last["pending"], "the stream ends once nothing is pending"
    finally:
        fast_may_finish.set(), slow_may_finish.set()
        board.state_pool.shutdown()


def test_state_stream_gives_up_at_its_limit(tmp_path):
    path = tmp_path / "accounts.json"
    path.write_text(json.dumps({"accounts": {"stuck": 1}, "disabled": []}))
    board = ui["Dashboard"].__new__(ui["Dashboard"])
    board.accounts_file, board.api_base = path, None
    board.proxy = ui["urlsplit"]("http://127.0.0.1:9")
    board.cache, board.state_jobs, board.state_lock = {}, {}, threading.Lock()
    board.state_pool = ThreadPoolExecutor(8)
    board.providers = lambda: {"reachable": True, "models": {}, "catalog": {}, "fallback_defaults": {"chains": {}}}
    board.provider_quota, board.recorded_provider_usage = dict, lambda cfg: None
    release = threading.Event()
    board.account = lambda alias, slot, cfg: release.wait(5) and {"alias": alias, "usage": {}}
    try:
        started = time.monotonic()
        states = list(board.state_stream(limit_s=0.3))
        assert time.monotonic() - started < 2 and states[-1]["pending"], "a stuck part never holds the stream open"
    finally:
        release.set()
        board.state_pool.shutdown()


def test_last_reply_seeks_the_newest_answer_per_model(tmp_path):
    traffic = runpy.run_path(str(Path(__file__).parents[1] / "scripts/account_traffic.py"))
    db_path = tmp_path / "traffic.sqlite3"
    db = sqlite3.connect(db_path)
    db.executescript(traffic["SCHEMA"])
    db.execute(traffic["ACCOUNT_INDEX_SQL"])
    headers = json.dumps([["anthropic-ratelimit-unified-5h-utilization", "0.25"]])
    db.executemany("INSERT INTO flows (id, started, status, served_by, response_headers) VALUES (?, ?, 200, ?, ?)",
                   [(str(i), i, f"a/claude-opus-5-{i % 2}", headers) for i in range(30_000)])
    db.commit()
    db.close()
    board = ui["Dashboard"].__new__(ui["Dashboard"])
    steps = []

    def counted(cfg):
        connection = ui["Dashboard"].database(board, cfg)
        connection.set_progress_handler(lambda: steps.append(1) or 0, 100)
        return connection

    board.database = counted
    _, at = board.last_reply("a", {"traffic_db": str(db_path)})
    assert at == 29_999
    assert len(steps) < 10, "never walk the account's whole history"


def test_settings_are_saved_with_a_backup_and_other_keys_kept(tmp_path):
    board, accounts = dashboard(tmp_path)
    saved = board.update({"order": ["b", "a"], "balance": {"strategy": "prefer", "prefer": "b"},
                          "disabled": ["a"], "traffic_days": 30})
    assert list(saved["accounts"]) == ["b", "a"]
    assert saved["balance"] == {"strategy": "prefer", "prefer": "b"}
    assert saved["disabled"] == ["a"] and saved["traffic_days"] == 30
    assert saved["renamed"] == {"old": "a"}
    assert (tmp_path / "accounts.json.before-ui").exists()
    assert oct(accounts.stat().st_mode & 0o777) == "0o600"


def test_fastest_and_its_options_are_saved(tmp_path):
    board, _ = dashboard(tmp_path)
    saved = board.update({"balance": {"strategy": "fastest", "metric": "ttft", "window_minutes": 30, "weights": [1]}})
    assert saved["balance"] == {"strategy": "fastest", "metric": "ttft", "window_minutes": 30}
    saved = board.update({"balance": {"strategy": "round-robin", "metric": "ttft", "window_minutes": 30}})
    assert saved["balance"] == {"strategy": "round-robin", "metric": "ttft", "window_minutes": 30}, \
        "options survive a switch to another strategy"
    assert "fastest" in ui["STRATEGIES"]


def test_state_shows_each_accounts_recent_speed_per_model(tmp_path):
    import sqlite3
    import time as clock
    traffic = runpy.run_path(str(Path(__file__).parents[1] / "scripts/account_traffic.py"))
    db_path = tmp_path / "traffic.sqlite3"
    db = sqlite3.connect(db_path)
    db.executescript(traffic["SCHEMA"])
    now = clock.time()
    db.execute("INSERT INTO flows (id, started, finished, first_token, model, served_by, status, url, output_tokens) "
               "VALUES ('1', ?, ?, ?, 'claude-opus-5-5', 'a/claude-opus-5-5', 200, '/v1/messages', 400)",
               (now - 600, now - 590, now - 598))
    db.commit()
    path = tmp_path / "accounts.json"
    path.write_text(json.dumps({"accounts": {"a": 1, "b": 2}, "traffic_db": str(db_path),
                                "balance": {"strategy": "fastest", "window_minutes": 30}}))
    board = ui["Dashboard"].__new__(ui["Dashboard"])
    board.accounts_file, board.api_base = path, None
    board.proxy = ui["urlsplit"]("http://127.0.0.1:9")
    board.cache, board.state_jobs, board.state_lock = {}, {}, threading.Lock()
    board.state_pool = ThreadPoolExecutor(4)
    board.providers = lambda: {"reachable": True, "models": {}, "catalog": {}, "fallback_defaults": {"chains": {}}}
    board.provider_quota, board.recorded_provider_usage = dict, lambda cfg: None
    board.account = lambda alias, slot, cfg: {"alias": alias, "usage": {}}
    try:
        accounts = {a["alias"]: a for a in board.state()["accounts"]}
        assert accounts["a"]["speed"]["models"] == {"claude-opus-5-5": {"tps": 50.0, "ttft": 2.0, "samples": 1}}
        assert accounts["b"]["speed"] == {"all": None, "models": {}}, "measured nothing: no rows, never zeros"
        cfg = json.loads(path.read_text())
        path.write_text(json.dumps({**cfg, "balance": {"strategy": "fastest", "window_minutes": 5}}))
        assert board.state()["accounts"][0]["speed"]["models"] == {}, "the configured window applies"
        path.write_text(json.dumps({**cfg, "traffic_db": None}))
        assert board.state()["accounts"][0]["speed"] is None, "no database: unknown"
    finally:
        board.state_pool.shutdown()


@pytest.mark.parametrize("change", [
    {"order": ["a"]},
    {"balance": {"strategy": "random"}},
    {"balance": {"strategy": "prefer", "prefer": "nobody"}},
    {"balance": {"strategy": "fastest", "metric": "latency"}},
    {"balance": {"strategy": "fastest", "window_minutes": 0}},
    {"balance": {"strategy": "fastest", "window_minutes": 1441}},
    {"balance": {"strategy": "fastest", "window_minutes": "60"}},
    {"disabled": ["nobody"]},
    {"traffic_days": 0},
    {"fallback": {"threshold": 0}},
    {"fallback": {"threshold": 101}},
    {"fallback": {"threshold": True}},
    {"fallback": {"on": {"timeout": True}}},
    {"fallback": {"on": {"auth": "yes"}}},
    {"fallback": {"chains": {"claude": "codex"}}},
    {"fallback": {"chains": {"claude": ["codex", " "]}}},
    {"fallback": {"chains": {"**": ["accounts"]}}},
    {"fallback": {"chains": {"Claude models": ["accounts"]}}},
    {"fallback": {"chains": {"*": ["accounts", "kimi; rm"]}}},
    {"fallback": {"chains": {"*": ["accounts"] * 65}}},
    {"failover_at": {"a": 0}},
    {"failover_at": {"a": 101}},
    {"failover_at": {"a": True}},
    {"failover_at": {"a": "20"}},
    {"failover_at": {"nobody": 20}},
    {"max_budget_usd": {"a": 0}},
    {"max_budget_usd": {"a": -1}},
    {"max_budget_usd": {"a": True}},
    {"max_budget_usd": {"a": "20"}},
    {"max_budget_usd": {"a": float("inf")}},
    {"max_budget_usd": {"nobody": 20}},
])
def test_invalid_settings_are_refused_and_nothing_is_written(tmp_path, change):
    board, accounts = dashboard(tmp_path)
    before = accounts.read_text()
    with pytest.raises(ValueError):
        board.update(change)
    assert accounts.read_text() == before


def test_failover_settings_are_saved_and_cleared(tmp_path):
    board, accounts = dashboard(tmp_path)
    fallback = {"chains": {"claude": ["accounts", " gemini-3-pro "], "gemini": ["gemini", "accounts"]},
                "on": {"rate_limit": True, "auth": True, "server_error": True, "model_unavailable": True}, "threshold": 90}
    saved = board.update({"fallback": fallback})
    assert saved["fallback"]["chains"]["claude"] == ["accounts", "gemini-3-pro"]
    model_keys = {"claude-fable*": ["accounts"], "claude-fable-5-1": ["accounts"]}
    assert board.update({"fallback": {"chains": model_keys}})["fallback"]["chains"] == model_keys
    saved = board.update({"fallback": fallback})
    assert saved["fallback"]["threshold"] == 90 and saved["fallback"]["on"]["server_error"] is True
    assert saved["fallback"]["on"]["model_unavailable"] is True
    assert board.update({"fallback": {"on": {"model_unavailable": False}}})["fallback"]["on"]["model_unavailable"] is False
    assert "threshold" not in board.update({"fallback": {**fallback, "threshold": None}})["fallback"]
    assert "fallback" not in board.update({"fallback": None})
    assert list(json.loads(accounts.read_text())["accounts"]) == ["a", "b"]


def test_failover_at_is_saved_per_account_cleared_and_never_applies_to_keys(tmp_path):
    board, accounts = dashboard(tmp_path)
    saved = board.update({"failover_at": {"a": 95, "b": 20}})
    assert saved["failover_at"] == {"a": 95, "b": 20}
    assert board.update({"failover_at": {"b": None}})["failover_at"] == {"a": 95}, "a patch touches only named accounts"
    assert board.update({"failover_at": {"a": 100}})["failover_at"] == {"a": 100}
    assert "failover_at" not in board.update({"failover_at": {"a": None}}), "no ceilings leaves the key out"
    cfg = json.loads(accounts.read_text())
    cfg["api_key_accounts"] = {"console": {"key": "fake"}}
    accounts.write_text(json.dumps(cfg))
    with pytest.raises(ValueError):
        board.update({"failover_at": {"console": 50}})
    before = accounts.read_text()
    with pytest.raises(TypeError):
        board.update({"failover_at": ["a"]})
    assert accounts.read_text() == before

def test_max_budget_is_saved_per_account_or_key_and_cleared(tmp_path):
    board, accounts = dashboard(tmp_path)
    cfg = json.loads(accounts.read_text())
    cfg["api_key_accounts"] = {"console": {"key": "fake"}}
    accounts.write_text(json.dumps(cfg))
    assert board.update({"max_budget_usd": {"a": 50, "console": 180.5}})["max_budget_usd"] == {"a": 50, "console": 180.5}
    assert board.update({"max_budget_usd": {"a": None}})["max_budget_usd"] == {"console": 180.5}, "a patch touches only named aliases"
    saved = board.update({"max_budget_usd": {"console": None}})
    assert "max_budget_usd" not in saved, "no budgets leaves the key out"
    assert saved["api_key_accounts"] == {"console": {"key": "fake"}}
    before = accounts.read_text()
    with pytest.raises(TypeError):
        board.update({"max_budget_usd": ["a"]})
    assert accounts.read_text() == before


def test_a_new_budget_amount_is_a_refill_and_an_unchanged_one_is_not(tmp_path, monkeypatch):
    board, accounts = dashboard(tmp_path)
    cfg = json.loads(accounts.read_text())
    accounts.write_text(json.dumps({**cfg, "max_budget_usd": {"a": 20}}))
    monkeypatch.setattr(ui["time"], "time", lambda: 2_000_000_000)
    saved = board.update({"disabled": []})
    assert saved["budget_refilled_at"] == {"a": ui["month_start"]()}, "a budget from before refills counts from the 1st"
    saved = board.update({"max_budget_usd": {"b": 10}})
    assert saved["budget_refilled_at"] == {"a": ui["month_start"](), "b": 2_000_000_000}, "setting one is a refill"
    monkeypatch.setattr(ui["time"], "time", lambda: 2_000_000_500)
    assert board.update({"max_budget_usd": {"b": 10}})["budget_refilled_at"]["b"] == 2_000_000_000, "unchanged: no refill"
    assert board.update({"max_budget_usd": {"b": 15}})["budget_refilled_at"]["b"] == 2_000_000_500, "a new amount refills"
    saved = board.update({"max_budget_usd": {"a": None, "b": None}})
    assert "budget_refilled_at" not in saved and "budget_refilled_at" not in json.loads(accounts.read_text())


def test_a_refill_drops_spend_read_for_the_old_refill(tmp_path, monkeypatch):
    path = tmp_path / "accounts.json"
    path.write_text(json.dumps({"main": "a", "accounts": {}, "api_key_accounts": {"console": {"key": "fake"}},
                                "max_budget_usd": {"console": 50}, "budget_refilled_at": {"console": 1_000}}))
    board = ui["Dashboard"].__new__(ui["Dashboard"])
    board.accounts_file, board.api_base = path, None
    board.proxy = ui["urlsplit"]("http://127.0.0.1:9")
    board.cache, board.state_jobs, board.state_lock = {}, {}, threading.Lock()
    board.state_pool = ThreadPoolExecutor(2)
    board.providers = lambda: {"reachable": True, "models": {}, "catalog": {}, "fallback_defaults": {"chains": {}}}
    board.provider_quota, board.recorded_provider_usage = dict, lambda cfg: None
    board.key_account = lambda alias, cfg: {"alias": alias, "kind": "api_key", "usage": {}, "spend_usd": 50,
                                            "spend_since": cfg["budget_refilled_at"][alias]}
    monkeypatch.setattr(ui["time"], "time", lambda: 2_000_000_000)
    try:
        assert board.state()["accounts"][0]["spend_since"] == 1_000
        saved = board.update({"max_budget_usd": {"console": 60}})
        assert all(a.get("spend_since") != 1_000 for a in saved["accounts"]), "a save never shows the old refill's spend"
        assert board.state()["accounts"][0]["spend_since"] == 2_000_000_000
    finally:
        board.state_pool.shutdown()


def test_spend_is_read_for_subscription_accounts_too(tmp_path):
    board, _ = dashboard(tmp_path)
    cfg = {"traffic_db": str(tmp_path / "missing.sqlite3")}
    assert board.spend("a", cfg) is None, "no traffic database: unknown, never zero"
    db_path = tmp_path / "traffic.sqlite3"
    db = sqlite3.connect(db_path)
    db.execute("CREATE TABLE flows (started REAL, status INTEGER, served_by TEXT, url TEXT, input_tokens INTEGER,"
               " cache_read_tokens INTEGER, output_tokens INTEGER, cache_write_tokens INTEGER,"
               " cache_write_1h_tokens INTEGER, response_body BLOB)")
    db.execute("INSERT INTO flows VALUES (?, 200, 'a/claude-opus-5-5', '/v1/messages', 1000000, 0, 0, 0, 0, NULL)",
               (time.time(),))
    db.commit()
    db.close()
    assert board.spend("a", {"traffic_db": str(db_path)}) == pytest.approx(4.0), "1M input tokens at opus list price"
    assert board.spend("b", {"traffic_db": str(db_path)}) == 0
    refilled = {"traffic_db": str(db_path), "budget_refilled_at": {"a": time.time() + 60}}
    assert board.spend("a", refilled) == 0, "a refill counts only what is spent after it"
    board.fetch = lambda alias, path: {}
    board.last_reply = lambda alias, cfg: ({}, None)
    budgeted = {"traffic_db": str(db_path), "max_budget_usd": {"a": 10}}
    assert board.account("a", "1", budgeted)["spend_usd"] == pytest.approx(4.0)
    assert board.account("b", "2", budgeted)["spend_usd"] is None, "no month-long query for an unbudgeted account"


def test_the_global_chain_names_any_provider_and_keeps_per_family_overrides(tmp_path):
    board, _ = dashboard(tmp_path)
    order = ["kimi", "accounts:1", "codex", "cursor-cli", "gemini", "grok", "local", "accounts", " gpt-6-luna "]
    saved = board.update({"fallback": {"chains": {"*": order, "codex": ["codex", "accounts"]}}})["fallback"]["chains"]
    assert saved["*"] == [*order[:-1], "gpt-6-luna"]
    assert saved["codex"] == ["codex", "accounts"]


def test_providers_come_from_the_router_model_list():
    class Opener:
        def open(self, url, timeout):
            assert url == "https://api.anthropic.com/v1/models"
            return io.BytesIO(json.dumps({"data": [
                {"display_name": "claude-opus-5-5 (anthropic)"},
                {"display_name": "gpt-6.1-sol (codex)"},
                {"display_name": "gemini-3-pro (gemini)"},
            ]}).encode())

    board = ui["Dashboard"].__new__(ui["Dashboard"])
    board.opener, board.cache = Opener(), {}
    providers = board.providers()
    assert providers["reachable"]
    assert providers["models"]["codex"] == ["gpt-6.1-sol"]
    assert providers["models"]["gemini"] == ["gemini-3-pro"]
    assert providers["models"]["cursor-cli"] == [], "a backend that is not signed in is listed empty"


def test_setup_tokens_are_recognised_and_read_usage_from_reply_headers():
    assert ui["inference_only"]("HTTP Error 401: Unauthorized")
    assert not ui["inference_only"](None)
    windows = ui["reply_usage"]([
        ("anthropic-ratelimit-unified-5h-utilization", "0.25"),
        ("anthropic-ratelimit-unified-5h-reset", "1793121600"),
        ("anthropic-ratelimit-unified-7d-utilization", "0.85"),
    ])
    assert windows["five_hour"]["utilization"] == 25.0
    assert windows["five_hour"]["resets_at"].startswith("2026-")
    assert windows["seven_day"] == {"utilization": 85.0, "resets_at": None}


TIERS = [{"name": "heavy", "match": ["opus", " sol "], "models": {"anthropic": "claude-opus-5-5", "codex": "sol[1m]", "cursor": "cursor:claude-opus-5"}}]


def test_tiers_are_validated_saved_and_kept_across_other_failover_edits(tmp_path):
    board, accounts = dashboard(tmp_path)
    saved = board.update({"fallback": {"tiers": TIERS}})["fallback"]
    assert saved["tiers"][0]["match"] == ["opus", "sol"], "keys are stripped"
    assert saved["tiers"][0]["models"]["codex"] == "sol[1m]", "aliases are accepted as destinations"
    edited = board.update({"fallback": {"on": {"auth": False}, "chains": {"claude": ["accounts"]}}})["fallback"]
    assert edited["tiers"] == saved["tiers"], "a failover edit without tiers keeps them"
    assert "tiers" not in board.update({"fallback": {"tiers": []}})["fallback"], "an empty list means router defaults"
    board.update({"fallback": {"tiers": TIERS}})
    assert "tiers" not in board.update({"fallback": None}).get("fallback", {})
    assert json.loads(accounts.read_text())["renamed"] == {"old": "a"}


def test_on_refusal_is_validated_saved_and_kept_across_other_failover_edits(tmp_path):
    board, accounts = dashboard(tmp_path)
    saved = board.update({"fallback": {"on_refusal": [" glm-5.4", "kimi-k3.1-pro"]}})["fallback"]
    assert saved["on_refusal"] == ["glm-5.4", "kimi-k3.1-pro"]
    edited = board.update({"fallback": {"on": {"auth": False}, "chains": {"claude": ["accounts"]}}})["fallback"]
    assert edited["on_refusal"] == saved["on_refusal"], "a failover edit without on_refusal keeps it"
    assert json.loads(accounts.read_text())["fallback"]["on_refusal"] == saved["on_refusal"]
    assert "on_refusal" not in board.update({"fallback": {"on_refusal": []}})["fallback"], "empty switches it off"


@pytest.mark.parametrize("on_refusal", ["glm-5.4", [""], ["glm 5"], [1], ["m"] * 9, ["x" * 200]])
def test_invalid_on_refusal_is_refused_and_nothing_is_written(tmp_path, on_refusal):
    board, accounts = dashboard(tmp_path)
    before = accounts.read_text()
    with pytest.raises(ValueError):
        board.update({"fallback": {"on_refusal": on_refusal}})
    assert accounts.read_text() == before


def tier(**kw):
    return {"name": "t", "match": ["k"], "models": {"codex": "gpt-x"}, **kw}


@pytest.mark.parametrize("tiers", [
    "opus",
    [tier(), tier(name="T", match=["other"])],
    [tier(), tier(name="u")],
    [tier(match=["a", "A"])],
    [tier(match=[])],
    [tier(match=[" "])],
    [tier(match=["x" * 65])],
    [tier(match=[str(i) for i in range(17)])],
    [tier(models={})],
    [tier(models={"gemini": "gemini-3-pro"})],
    [tier(models={"codex": "bad id"})],
    [tier(models={"codex": "x" * 129})],
    [tier(name="")],
    [{"name": "t", "match": ["k"]}],
    [{**tier(), "extra": 1}],
    [tier(name=f"n{i}", match=[f"k{i}"]) for i in range(25)],
    [tier(name=f"n{i}", match=[f"k{i}" + "x" * 50 for _ in range(1)], models={"anthropic": "a" * 128, "codex": "b" * 128, "cursor": "c" * 128})
     for i in range(24)],
])
def test_invalid_tiers_are_refused_and_nothing_is_written(tmp_path, tiers):
    board, accounts = dashboard(tmp_path)
    before = accounts.read_text()
    with pytest.raises(ValueError):
        board.update({"fallback": {"tiers": tiers}})
    assert accounts.read_text() == before


def test_router_defaults_travel_through_the_provider_read():
    defaults = {"chains": {"claude": ["accounts", "codex"]}, "tiers": TIERS}

    class Opener:
        def open(self, url, timeout):
            return io.BytesIO(json.dumps({"data": [{"display_name": "gpt-6.1-sol (codex)"}], "fallback_defaults": defaults}).encode())

    board = ui["Dashboard"].__new__(ui["Dashboard"])
    board.opener, board.cache = Opener(), {}
    assert board.providers()["fallback_defaults"] == defaults

    class Down:
        def open(self, url, timeout):
            raise OSError("down")

    board.opener, board.cache = Down(), {}
    assert board.providers() == {"reachable": False, "models": {n: [] for n in ui["PROVIDERS"]}, "fallback_defaults": None, "catalog": {}}


@pytest.mark.parametrize("model", ["opus", "opus[1m]", "sonnet", "claude-opus-5-5[1m]"])
def test_anthropic_equivalence_requires_a_full_upstream_model_id(tmp_path, model):
    board, accounts = dashboard(tmp_path)
    before = accounts.read_text()
    with pytest.raises(ValueError, match="full claude-.*model id"):
        board.update({"fallback": {"tiers": [tier(models={"anthropic": model})]}})
    assert accounts.read_text() == before


def usage_board(tmp_path, columns=True):
    import sqlite3
    import time as clock
    board, accounts = dashboard(tmp_path)
    db_path = tmp_path / "traffic.sqlite3"
    cfg = json.loads(accounts.read_text())
    accounts.write_text(json.dumps({**cfg, "traffic_db": str(db_path)}))
    db = sqlite3.connect(db_path)
    tokens = ", input_tokens INTEGER, cache_read_tokens INTEGER, output_tokens INTEGER" if columns else ""
    db.execute("CREATE TABLE flows (id TEXT, started REAL, client_ip TEXT, client_host TEXT, client_user TEXT, "
               f"launch_cwd TEXT, cwd TEXT, session_id TEXT, account TEXT, served_by TEXT, model TEXT, url TEXT, status INTEGER, api_key TEXT{tokens})")
    now = clock.time()
    rows = [
        # id, age, host, session, served_by, url, tokens
        ("1", 60, "vm-a", "s1", "a/claude-opus-5-5", "/v1/messages", (100, 1000, 10)),
        ("2", 50, "vm-a", "s1", "b/claude-opus-5-5", "/v1/messages", (50, 500, 5)),
        ("3", 40, "vm-a", "s2", "a/claude-opus-5-5", "/v1/messages", None),
        ("4", 30, "vm-b", "s3", "codex/gpt-5.6", "/v1/messages", (7, 0, 3)),
        ("5", 20, "vm-b", "s3", None, "/v1/messages/count_tokens", (999, 0, 0)),
        ("6", 10 * 86400, "vm-b", "old", "a/claude-opus-5-5", "/v1/messages", (5, 5, 5)),
    ]
    for flow_id, age, host, session, served, url, counts in rows:
        values = [flow_id, now - age, None, host, "dev", None, "/work", session, None, served, "claude-opus-5-5", url, 200, "laptop" if flow_id == "1" else None]
        if columns:
            values += list(counts or (None, None, None))
        db.execute(f"INSERT INTO flows VALUES ({','.join('?' * len(values))})", values)
    db.commit()
    return board


def test_usage_totals_per_machine_session_and_account(tmp_path):
    usage = usage_board(tmp_path).usage(24)
    assert usage["total"]["requests"] == 4 and usage["total"]["sessions"] == 3
    assert usage["total"]["tokens"] == {"input": 157, "cache_read": 1500, "output": 18}
    assert usage["total"]["tokens_reported"] == 3
    hosts = {h["host"]: h for h in usage["by_host"]}
    assert [h["host"] for h in usage["by_host"]] == ["vm-a", "vm-b"]  # most tokens first
    assert hosts["vm-a"]["sessions"] == 2 and hosts["vm-a"]["requests"] == 3
    assert hosts["vm-a"]["tokens"] == {"input": 150, "cache_read": 1500, "output": 15}
    first = usage["by_session"][0]
    assert first["session_id"] == "s1" and first["host"] == "vm-a" and first["accounts"] == {"a": 1, "b": 1}
    unreported = next(s for s in usage["by_session"] if s["session_id"] == "s2")
    assert unreported["tokens_reported"] == 0 and unreported["tokens"] == {"input": 0, "cache_read": 0, "output": 0}
    accounts = {a["account"]: a for a in usage["by_account"]}
    assert accounts["a"]["requests"] == 2 and accounts["codex"]["tokens"]["output"] == 3
    by_key = {entry["api_key"]: entry for entry in usage["by_key"]}
    assert by_key["laptop"]["requests"] == 1
    assert by_key["Unknown / pre-key"]["requests"] == 3


def test_usage_on_a_database_without_token_columns_reports_tokens_unknown(tmp_path):
    usage = usage_board(tmp_path, columns=False).usage(24)
    assert usage["total"]["requests"] == 4 and usage["tokens_recorded"] is False
    assert usage["total"]["tokens_reported"] == 0


def safeguard_board(tmp_path, legacy=False):
    board, accounts = dashboard(tmp_path)
    board.links = None
    path = tmp_path / "safeguard.sqlite3"
    accounts.write_text(json.dumps({**json.loads(accounts.read_text()), "traffic_db": str(path)}))
    schema = runpy.run_path(str(Path(__file__).parents[1] / "scripts/account_traffic.py"))["SCHEMA"]
    if legacy:
        schema = schema.replace(",\n    stop_reason TEXT, refusal_category TEXT", "")
    db = sqlite3.connect(path)
    db.executescript(schema)
    now = time.time()
    entries = [
        ("old", 300, "mixed", None, None),
        ("normal-old", 200, "mixed", "end_turn", None),
        ("latest-refusal", 100, "mixed", "refusal", "general_harms"),
        ("known-refusal", 200, "known", "refusal", "cyber"),
        ("known-latest", 100, "known", "end_turn", None),
        ("zero", 100, "zero", "end_turn", None),
    ]
    for flow_id, age, session, stop, category in entries:
        columns = ["id", "started", "session_id", "model", "url", "status", "client_host",
                   "request_headers", "response_headers", "request_body", "response_body"]
        values = [flow_id, now - age, session, "claude-opus-5-5", "/v1/messages", 200, "host",
                  "[]", "[]", zlib.compress(b"{}"), zlib.compress(b"{}")]
        if not legacy:
            columns += ["stop_reason", "refusal_category"]
            values += [stop, category]
        db.execute(f"INSERT INTO flows ({','.join(columns)}) VALUES ({','.join('?' * len(values))})", values)
    db.commit()
    db.close()
    return board


def test_traffic_flow_and_sessions_expose_structured_safeguards(tmp_path):
    board = safeguard_board(tmp_path)
    rows = board.traffic({})["rows"]
    assert rows[0]["stop_reason"] == "end_turn" and rows[0]["refusal_category"] is None
    assert {row["id"] for row in board.traffic({"q": "refusal"})["rows"]} == {"latest-refusal", "known-refusal"}
    assert [row["id"] for row in board.traffic({"q": "general_harms"})["rows"]] == ["latest-refusal"]
    detail = board.flow("latest-refusal")
    assert (detail["stop_reason"], detail["refusal_category"]) == ("refusal", "general_harms")

    found = {session["session_id"]: session for session in board.sessions()["sessions"]}
    assert (found["mixed"]["stop_reason"], found["mixed"]["refusal_category"], found["mixed"]["refusal_count"]) == (
        "refusal", "general_harms", None), "one pre-migration row makes the total unknown, not an undercount"
    assert (found["known"]["stop_reason"], found["known"]["refusal_category"], found["known"]["refusal_count"]) == (
        "end_turn", None, 1)
    assert found["zero"]["refusal_count"] == 0, "a fully recorded session can have a real zero"


def test_legacy_schema_has_unknown_safeguards_and_remains_searchable(tmp_path):
    board = safeguard_board(tmp_path, legacy=True)
    row = board.traffic({"q": "claude-opus"})["rows"][0]
    assert (row["stop_reason"], row["refusal_category"]) == (None, None)
    assert board.traffic({"q": "refusal"}) == {"rows": []}
    session = board.sessions()["sessions"][0]
    assert (session["stop_reason"], session["refusal_category"], session["refusal_count"]) == (None, None, None)
    detail = board.flow("latest-refusal")
    assert (detail["stop_reason"], detail["refusal_category"]) == (None, None)


def test_safeguard_rendering_marks_http_200_and_keeps_latest_independent_of_count():
    page = (Path(__file__).parents[1] / "scripts/account_ui.html").read_text()
    assert 'r.status >= 400 || refusal ? "status-bad"' in page
    assert '<span class="status-bad">latest: safeguard' in page
    assert '"stop_reason", "refusal_category", "error"' in page
    assert "${latestSafeguard}" in page and 's.refusal_count == null ? "count unknown"' in page
    assert "esc(r.refusal_category)" in page and "esc(s.refusal_category)" in page


def test_api_keys_are_created_once_stored_hashed_and_revoked(tmp_path):
    board, accounts = dashboard(tmp_path)
    created = board.update({"api_keys": {"create": "laptop"}})
    key = created["created_key"]
    assert key.startswith("ccp-") and len(key) > 40
    stored = json.loads(accounts.read_text())["api_keys"]
    assert [k["name"] for k in stored] == ["laptop"]
    assert key not in accounts.read_text(), "only the hash is saved"
    assert stored[0]["sha256"] == ui["key_hash"](key)
    assert "created_key" not in board.update({"traffic_days": 5})
    board.update({"api_keys": {"revoke": stored[0]["id"]}})
    assert "api_keys" not in json.loads(accounts.read_text())


@pytest.mark.parametrize("change", [{"create": ""}, {"create": "x" * 65}, {"revoke": "nope"}, {"rename": "a"}])
def test_invalid_api_key_changes_are_refused(tmp_path, change):
    board, accounts = dashboard(tmp_path)
    before = accounts.read_text()
    with pytest.raises(ValueError):
        board.update({"api_keys": change})
    assert accounts.read_text() == before


def test_kimi_is_an_equivalence_destination():
    tiers = [{"name": "heavy", "match": ["opus", "kimi-k3.1-pro-highspeed"],
              "models": {"anthropic": "claude-opus-5-5", "kimi": "kimi-k3.1-pro-highspeed"}}]
    assert ui["checked_tiers"](tiers) == tiers


def test_a_vendor_login_takes_its_full_model_id_per_tier():
    tiers = [{"name": "heavy", "match": ["opus"],
              "models": {"nvidia": "nvidia/moonshotai/kimi-k3.1-pro", "kilo": "kilo/meta/muse-ember-1.1:free",
                         "openrouter": "openrouter/nvidia/nemotron-3-ultra-550b-a55b:free"}}]
    assert ui["checked_tiers"](tiers) == tiers
    with pytest.raises(ValueError, match="vendor"):
        ui["checked_tiers"]([{"name": "heavy", "match": ["opus"], "models": {"zro": "deepseek-v4.1-flash"}}])


def test_catalogue_identity_is_independent_of_display_labels():
    catalog = {"kimi": {"label": "Kimi", "family": "kimi", "models": ["k3.1-pro"],
                        "balance_base_url": "https://api.moonshot.ai/v1"}}

    class Opener:
        def open(self, url, timeout):
            return io.BytesIO(json.dumps({"data": [{"id": "k3.1-pro", "provider": "kimi", "display_name": "Friendly model"}],
                                         "provider_catalog": catalog}).encode())

    board = ui["Dashboard"].__new__(ui["Dashboard"])
    board.opener, board.cache = Opener(), {}
    assert board.providers()["models"]["kimi"] == ["k3.1-pro"]
    assert board.providers()["catalog"] == catalog


def test_a_console_key_account_is_shown_and_toggled_but_its_key_never_leaves_the_file(tmp_path):
    board, accounts = dashboard(tmp_path)
    cfg = json.loads(accounts.read_text())
    cfg["api_key_accounts"] = {"console": {"key": "sk-ant-api03-fake-test-key", "preferred": True}}
    accounts.write_text(json.dumps(cfg))
    saved = board.update({"disabled": ["console"], "order": ["b", "a"]})
    assert saved["disabled"] == ["console"]
    assert saved["api_key_accounts"]["console"]["key"] == "sk-ant-api03-fake-test-key", "kept on every write"
    card = board.key_account("console", saved)
    assert card == {"alias": "console", "kind": "api_key", "preferred": True, "disabled": True,
                    "usage": {}, "usage_at": None, "token_only": False, "error": None,
                    "slot": None, "email": None, "plan": "api key", "spend_usd": None, "spend_since": None}
    assert "sk-ant" not in json.dumps(card)
    with pytest.raises(ValueError):
        board.update({"balance": {"strategy": "prefer", "prefer": "console"}})


@pytest.mark.parametrize("minutes", [1, 5, 15])
def test_insights_handler_accepts_minute_ranges_and_filters(minutes):
    from types import SimpleNamespace

    received, replies = [], []
    board = SimpleNamespace(insights=lambda *args: received.append(args) or {"traffic_db": True})
    handler_type = ui["handler"](board)
    request = handler_type.__new__(handler_type)
    request.path = f"/api/insights?hours={minutes / 60}&account=acme&model=sol"
    request.reply = lambda status, body: replies.append((status, body))
    request.do_GET()
    assert received == [(minutes / 60, "acme", "sol")]
    assert replies == [(200, {"traffic_db": True})]


@pytest.mark.parametrize("hours", ["0", "-1", "25", "nan", "inf", "oops"])
def test_insights_handler_rejects_invalid_range_without_reading_database(hours):
    from types import SimpleNamespace

    replies = []
    handler_type = ui["handler"](SimpleNamespace())
    request = handler_type.__new__(handler_type)
    request.path = f"/api/insights?hours={hours}"
    request.reply = lambda status, body: replies.append((status, body))
    request.do_GET()
    assert replies[0][0] == 400


def test_reply_usage_rounds_like_the_proxy():
    usage = ui["reply_usage"]([("anthropic-ratelimit-unified-5h-utilization", "0.29")])
    assert usage["five_hour"]["utilization"] == 29, "0.29 * 100 is 28.999999999999996 unrounded"
