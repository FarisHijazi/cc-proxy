"""An alias's spend since a time: official prices times each reply's exact usage."""

import ast
import calendar
import json
import runpy
import sqlite3
import zlib
from pathlib import Path

import pytest

spend = runpy.run_path(str(Path(__file__).parents[1] / "scripts/account_key_spend.py"))
NOW = calendar.timegm((2026, 11, 24, 12, 0, 0))


def test_prices_match_the_longest_id_and_dated_ids_and_haiku_long_prompts():
    assert spend["price"]("claude-opus-5-5")["input"] == 4
    assert spend["price"]("claude-opus-5")["input"] == 5
    assert spend["price"]("claude-haiku-4-5-20251001")["output"] == 5
    assert spend["price"]("claude-haiku-5-5", 100_001)["input"] == 0.5
    assert spend["price"]("claude-haiku-5-5", 100_000)["input"] == 0.1
    assert spend["price"]("claude-opus-5-55") is None


def test_a_reply_is_priced_per_token_kind():
    tokens = {"input": 1_000, "cache_write": 800, "cache_write_1h": 300, "cache_read": 5_000, "output": 100}
    # opus 5.5: 200 uncached x4 + 500 5m x5 + 300 1h x8 + 5000 read x0.2 + 100 out x20, per MTok
    assert spend["reply_cost"]("claude-opus-5-5", tokens) == pytest.approx((800 + 2500 + 2400 + 1000 + 2000) / 1e6)
    dearest = spend["reply_cost"]("claude-unknown-9", tokens)
    assert dearest >= spend["reply_cost"]("claude-fable-5-1", tokens), "an unknown model is never cheap"


def test_the_month_starts_on_the_first_at_midnight_utc():
    assert spend["month_start"](NOW) == calendar.timegm((2026, 11, 1, 0, 0, 0))


def flows(tmp_path):
    db = sqlite3.connect(tmp_path / "traffic.sqlite3")
    db.execute("CREATE TABLE flows (started REAL, status INTEGER, served_by TEXT, url TEXT, input_tokens INTEGER, "
               "cache_read_tokens INTEGER, output_tokens INTEGER, cache_write_tokens INTEGER, "
               "cache_write_1h_tokens INTEGER, response_body BLOB)")
    return db


def test_spend_seeks_the_answered_account_index_instead_of_scanning_other_flows(tmp_path):
    source = Path(__file__).parents[1] / "scripts/account_traffic.py"
    constants = {t.id: ast.literal_eval(node.value) for node in ast.parse(source.read_text()).body
                 if isinstance(node, ast.Assign) for t in node.targets
                 if isinstance(t, ast.Name) and t.id in {"SCHEMA", "ACCOUNT_INDEX_SQL"}}
    db = sqlite3.connect(tmp_path / "traffic.sqlite3")
    db.executescript(constants["SCHEMA"])
    db.execute(constants["ACCOUNT_INDEX_SQL"])
    db.executemany("INSERT INTO flows (id, started, status, served_by) VALUES (?, ?, ?, ?)",
                   [(str(i), NOW - i, 200, "other/claude-sonnet-5-5") for i in range(20_000)])
    db.execute("INSERT INTO flows (id,started,status,served_by,input_tokens,output_tokens,cache_write_tokens) "
               "VALUES ('key', ?, 200, 'key_a/claude-sonnet-5-5', 0, 1000000, 0)", (NOW,))
    steps = []
    db.set_progress_handler(lambda: steps.append(1) or 0, 100)
    assert spend["spend_since"](db, "key_a", spend["month_start"](NOW)) == pytest.approx(10.0)
    assert len(steps) < 10, "the real monthly calculation must not visit 20,000 unrelated rows"
    assert spend["spend_since"](db, "KEY_A", spend["month_start"](NOW)) == pytest.approx(10.0), "retain LIKE's case-insensitive alias semantics"
    db.close()


def indexed_flows(tmp_path):
    traffic = runpy.run_path(str(Path(__file__).parents[1] / "scripts/account_traffic.py"))
    db = sqlite3.connect(tmp_path / "traffic.sqlite3")
    db.executescript(traffic["SCHEMA"])
    db.execute(traffic["ACCOUNT_INDEX_SQL"])
    return db


def test_spend_never_walks_the_aliass_earlier_months(tmp_path):
    db = indexed_flows(tmp_path)
    last_month = calendar.timegm((2026, 10, 15, 0, 0, 0))
    db.executemany("INSERT INTO flows (id, started, status, served_by, output_tokens, cache_write_tokens) "
                   "VALUES (?, ?, 200, ?, 1000000, 0)",
                   [(str(i), last_month + i, f"key_a/claude-sonnet-5-{i % 3}") for i in range(30_000)])
    db.execute("INSERT INTO flows (id, started, status, served_by, input_tokens, output_tokens, cache_write_tokens) "
               "VALUES ('now', ?, 200, 'Key_A/claude-sonnet-5-5', 0, 1000000, 0)", (NOW,))
    assert sorted(spend["answered_identities"](db, "key_a")) == [
        "Key_A/claude-sonnet-5-5", *(f"key_a/claude-sonnet-5-{i}" for i in range(3))]
    steps = []
    db.set_progress_handler(lambda: steps.append(1) or 0, 100)
    assert spend["spend_since"](db, "key_a", spend["month_start"](NOW)) == pytest.approx(10.0)
    assert len(steps) < 10, "one index seek per model, bounded by started, not 30,000 rows of earlier months"


def test_spend_counts_only_this_months_answered_messages_of_that_key(tmp_path):
    db = flows(tmp_path)
    url = "https://api.anthropic.com/v1/messages?beta=true"
    reply = zlib.compress(json.dumps({"usage": {"input_tokens": 0, "cache_creation_input_tokens": 1_000_000,
                                                "cache_creation": {"ephemeral_1h_input_tokens": 1_000_000},
                                                "cache_read_input_tokens": 0, "output_tokens": 0}}).encode())
    rows = [
        (NOW - 60, 200, "key_a/claude-sonnet-5-5", url, 0, 0, 1_000_000, 0, 0, None),   # $10 output
        (NOW - 30, 200, "key_a/claude-sonnet-5-5", url, None, None, None, None, None, reply),  # $4: 1M 1h writes, old row
        (NOW - 30, 400, "key_a/claude-sonnet-5-5", url, 0, 0, 1_000_000, 0, 0, None),   # refused: free
        (NOW - 30, 200, "key_a/claude-sonnet-5-5", url.replace("messages", "messages/count_tokens"), 9, 0, 9, 0, 0, None),
        (NOW - 30, 200, "keyXa/claude-sonnet-5-5", url, 0, 0, 1_000_000, 0, 0, None),   # another alias (LIKE escape)
        (calendar.timegm((2026, 10, 31, 23, 59, 0)), 200, "key_a/claude-sonnet-5-5", url, 0, 0, 1_000_000, 0, 0, None),
    ]
    db.executemany("INSERT INTO flows VALUES (?,?,?,?,?,?,?,?,?,?)", rows)
    assert spend["spend_since"](db, "key_a", spend["month_start"](NOW)) == pytest.approx(14.0)


def test_spend_counts_only_replies_since_the_refill(tmp_path):
    db = flows(tmp_path)
    url = "https://api.anthropic.com/v1/messages"
    db.executemany("INSERT INTO flows VALUES (?,?,?,?,?,?,?,?,?,?)", [
        (NOW - 120, 200, "key_a/claude-sonnet-5-5", url, 0, 0, 1_000_000, 0, 0, None),  # before the refill
        (NOW - 30, 200, "key_a/claude-sonnet-5-5", url, 0, 0, 500_000, 0, 0, None),
    ])
    assert spend["spend_since"](db, "key_a", NOW - 60) == pytest.approx(5.0)
    assert spend["spend_since"](db, "key_a", NOW + 1) == 0
