"""Per-account speeds from the traffic database, shared by the dashboard and the "fastest" balance strategy."""

import runpy
import sqlite3
from pathlib import Path

import pytest

scripts = Path(__file__).parents[1] / "scripts"
traffic = runpy.run_path(str(scripts / "account_traffic.py"))
NOW = 1_000_000.0


def flow(db, id, ago, *, session="s1", host="laptop", model="claude-opus-5-5", served="a@example.com/claude-opus-5-5",
         status=200, account="proxy-account-a@example.com", ttft=1.0, duration=11.0, tokens=(100, 900, 500),
         url="https://api.anthropic.com/v1/messages?beta=true"):
    started = NOW - ago
    db.execute(
        "INSERT INTO flows (id, started, finished, first_byte, first_token, session_id, client_host, model, served_by, "
        "status, account, url, input_tokens, cache_read_tokens, output_tokens) VALUES (?,?,?,?,?,?,?,?,?,?,?,?,?,?,?)",
        (id, started, started + duration, started + (ttft or 0.5), started + ttft if ttft else None, session, host,
         model, served, status, account, url, *tokens))


@pytest.fixture
def db():
    db = sqlite3.connect(":memory:")
    db.executescript(traffic["SCHEMA"])
    return db


speeds_module = runpy.run_path(str(scripts / "account_insights.py"))
speeds, speed_options = speeds_module["speeds"], speeds_module["speed_options"]


def test_speeds_per_account_and_model_over_the_window(db):
    flow(db, "1", 60)  # 500 tokens over 10 s after a 1 s TTFT
    flow(db, "2", 120, ttft=3.0, duration=5.0, tokens=(1, 0, 400))  # 200 tok/s
    flow(db, "3", 180, model="claude-opus-5-5[1m]", ttft=2.0, duration=7.0, tokens=(1, 0, 100))  # 20 tok/s
    flow(db, "4", 60, served="b@example.com/claude-haiku-5", model="claude-haiku-5", ttft=0.5, duration=2.5,
         tokens=(1, 0, 300), account="proxy-account-b@example.com")
    flow(db, "5", 30, served="codex/gpt-6.1-sol", model="claude-opus-5-5")
    flow(db, "old", 2 * 3600)
    flow(db, "count", 60, url="https://api.anthropic.com/v1/messages/count_tokens")
    flow(db, "refused", 60, status=429, ttft=0.1)
    result = speeds(db, 60, NOW)
    assert set(result) == {"a@example.com", "b@example.com", "codex"}
    a = result["a@example.com"]
    assert a["models"] == {"claude-opus-5-5": {"tps": 50.0, "ttft": 2.0, "samples": 3}}, "median, [1m] folded in"
    assert a["all"] == a["models"]["claude-opus-5-5"]
    assert result["b@example.com"]["models"] == {"claude-haiku-5": {"tps": 150.0, "ttft": 0.5, "samples": 1}}
    assert "claude-opus-5-5" not in result["codex"]["models"], "keyed by the model that answered"
    assert speeds(db, 1.5, NOW)["a@example.com"]["all"]["samples"] == 1, "the window narrows the samples"


def test_speeds_of_nothing_and_of_untimeable_calls_are_absent_not_zero(db):
    assert speeds(db, 60, NOW) == {}
    flow(db, "instant", 60, ttft=1.0, duration=1.0)  # zero generation time: a TTFT but no tokens/s
    flow(db, "silent", 50, ttft=1.0, tokens=(1, 0, 0))  # no output tokens
    flow(db, "unstreamed", 40, ttft=None)  # no first token at all
    entry = speeds(db, 60, NOW)["a@example.com"]["models"]["claude-opus-5-5"]
    assert entry == {"tps": None, "ttft": 1.0, "samples": 2}
    old = sqlite3.connect(":memory:")
    old.execute("CREATE TABLE flows (id TEXT, started REAL, model TEXT)")
    assert speeds(old, 60, NOW) == {}, "a database from before timings were recorded"


def test_speed_options_defaults_and_refusals():
    assert speed_options({}) == ("tps", 60)
    assert speed_options({"metric": "ttft", "window_minutes": 1440}) == ("ttft", 1440)
    for bad in ({"metric": "speed"}, {"window_minutes": 0}, {"window_minutes": 1441}, {"window_minutes": 2.5},
                {"window_minutes": False}, {"window_minutes": None}):
        with pytest.raises(ValueError):
            speed_options(bad)
