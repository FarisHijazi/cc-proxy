"""Prometheus /metrics: the insights traffic as counters, histograms and gauges, read incrementally from the DB."""

import json
import runpy
import sqlite3
import threading
import time
import urllib.request
from http.server import ThreadingHTTPServer
from pathlib import Path

import pytest
from prometheus_client.parser import text_string_to_metric_families

scripts = Path(__file__).parents[1] / "scripts"
traffic = runpy.run_path(str(scripts / "account_traffic.py"))
Metrics = runpy.run_path(str(scripts / "account_metrics.py"))["Metrics"]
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


def live(db, at, inflight=(), connections=()):
    db.execute("INSERT OR REPLACE INTO live VALUES ('now', ?, ?)",
               (at, json.dumps({"connections": list(connections), "inflight": list(inflight), "dropped": 0})))


def samples(text):
    """{(sample name, frozenset(labels)): value}, parsed by the official client so the format is checked too."""
    return {(s.name, frozenset(s.labels.items())): s.value
            for family in text_string_to_metric_families(text) for s in family.samples}


def value(parsed, name, **labels):
    return parsed.get((name, frozenset(labels.items())))


@pytest.fixture
def db():
    db = sqlite3.connect(":memory:")
    db.executescript(traffic["SCHEMA"])
    return db


def test_counts_by_account_model_and_status(db):
    flow(db, "1", 60)
    flow(db, "2", 60, served="codex/gpt-6.1-sol", tokens=(10, 0, 20))
    flow(db, "3", 60, served=None, status=429, model="sol", ttft=None, tokens=(None, None, None))
    flow(db, "4", 60, url="https://api.anthropic.com/v1/messages/count_tokens?beta=true")
    m = samples(Metrics().scrape(db, NOW))
    a, codex = {"account": "a@example.com", "model": "claude-opus-5-5"}, {"account": "codex", "model": "gpt-6.1-sol"}
    assert value(m, "cc_proxy_requests_total", **a, status="200") == 1
    assert value(m, "cc_proxy_requests_total", **codex, status="200") == 1
    assert value(m, "cc_proxy_requests_total", account="a@example.com", model="sol", status="429") == 1
    assert value(m, "cc_proxy_errors_total", account="a@example.com", model="sol") == 1
    assert value(m, "cc_proxy_fallbacks_total", **codex) == 1, "Opus asked, Sol answered"
    assert value(m, "cc_proxy_fallbacks_total", **a) == 0
    assert value(m, "cc_proxy_tokens_total", **a, type="cache_read") == 900
    assert value(m, "cc_proxy_tokens_total", **codex, type="output") == 20
    assert value(m, "cc_proxy_tokens_total", account="a@example.com", model="sol", type="output") is None
    assert sum(v for (name, _), v in m.items() if name == "cc_proxy_requests_total") == 3, "count_tokens is left out"


def test_histograms_hold_ttft_and_speed(db):
    flow(db, "1", 60, ttft=1.0, duration=11.0, tokens=(1, 0, 500))  # 50 tok/s
    flow(db, "2", 60, ttft=4.0, duration=14.0, tokens=(1, 0, 1000))  # 100 tok/s
    m = samples(Metrics().scrape(db, NOW))
    a = {"account": "a@example.com", "model": "claude-opus-5-5"}
    assert value(m, "cc_proxy_ttft_seconds_count", **a) == 2
    assert value(m, "cc_proxy_ttft_seconds_sum", **a) == 5.0
    assert value(m, "cc_proxy_ttft_seconds_bucket", **a, le="1") == 1
    assert value(m, "cc_proxy_ttft_seconds_bucket", **a, le="5") == 2
    assert value(m, "cc_proxy_ttft_seconds_bucket", **a, le="+Inf") == 2
    assert value(m, "cc_proxy_output_tokens_per_second_bucket", **a, le="50") == 1
    assert value(m, "cc_proxy_output_tokens_per_second_bucket", **a, le="100") == 2


def test_later_scrapes_count_only_new_rows_and_start_from_the_active_window(db):
    flow(db, "old", 3600)  # before this process's window: never counted
    flow(db, "1", 60)
    metrics = Metrics()
    a = {"account": "a@example.com", "model": "claude-opus-5-5", "status": "200"}
    assert value(samples(metrics.scrape(db, NOW)), "cc_proxy_requests_total", **a) == 1
    assert value(samples(metrics.scrape(db, NOW)), "cc_proxy_requests_total", **a) == 1, "no double counting"
    flow(db, "2", 1)
    assert value(samples(metrics.scrape(db, NOW)), "cc_proxy_requests_total", **a) == 2


def test_active_sessions_and_machines_expire(db):
    flow(db, "1", 60, session="s1", host="laptop")
    flow(db, "2", 60, session="s2", host="box", served="codex/gpt-6.1-sol")
    metrics = Metrics()
    m = samples(metrics.scrape(db, NOW))
    assert value(m, "cc_proxy_active_sessions", account="a@example.com") == 1
    assert value(m, "cc_proxy_active_sessions", account="codex") == 1
    assert value(m, "cc_proxy_active_machines") == 2
    later = samples(metrics.scrape(db, NOW + 3600))
    assert value(later, "cc_proxy_active_machines") == 0
    assert value(later, "cc_proxy_active_sessions", account="codex") == 0


def test_live_gauges_and_stale_snapshot_is_unknown(db):
    flow(db, "1", 60)
    live(db, NOW - 2, inflight=[{"served_by": "a@example.com/claude-opus-5-5", "account": "proxy-account-a@example.com"},
                                {"served_by": None, "account": "proxy-account-b@example.com"}],
         connections=["100.64.0.1", "100.64.0.1", "100.64.0.2"])
    metrics = Metrics()
    m = samples(metrics.scrape(db, NOW))
    assert value(m, "cc_proxy_inflight", account="a@example.com", model="claude-opus-5-5") == 1
    assert value(m, "cc_proxy_inflight", account="b@example.com", model="unknown") == 1
    assert (value(m, "cc_proxy_open_connections"), value(m, "cc_proxy_connected_client_ips")) == (3, 2)
    assert value(m, "cc_proxy_recorder_up") == 1
    stale = samples(metrics.scrape(db, NOW + 120))
    assert value(stale, "cc_proxy_recorder_up") == 0
    assert value(stale, "cc_proxy_open_connections") is None, "a stale snapshot is unknown, not zero"
    assert value(stale, "cc_proxy_inflight", account="a@example.com", model="claude-opus-5-5") is None


def test_recorder_lag_queue_drops_and_wal_size(tmp_path):
    db = sqlite3.connect(tmp_path / "traffic.sqlite3", isolation_level=None)
    db.execute("PRAGMA journal_mode=WAL")
    db.executescript(traffic["SCHEMA"])
    flow(db, "late", 30)  # rowid order is end order: a later row can have started earlier
    flow(db, "1", 90)
    db.execute("INSERT OR REPLACE INTO live VALUES ('now', ?, ?)",
               (NOW - 2, json.dumps({"connections": [], "inflight": [], "dropped": 7, "queued": 5000})))
    m = samples(Metrics().scrape(db, NOW))
    assert value(m, "cc_proxy_recorder_newest_flow_timestamp_seconds") == NOW - 30
    assert value(m, "cc_proxy_recorder_queued") == 5000
    assert value(m, "cc_proxy_recorder_dropped_total") == 7
    wal = (tmp_path / "traffic.sqlite3-wal").stat().st_size
    assert wal > 0 and value(m, "cc_proxy_traffic_wal_bytes") == wal


def test_idle_pairs_read_zero_in_flight(db):
    flow(db, "1", 60)
    live(db, NOW)
    m = samples(Metrics().scrape(db, NOW))
    assert value(m, "cc_proxy_inflight", account="a@example.com", model="claude-opus-5-5") == 0


def test_label_values_are_escaped(db):
    flow(db, "1", 60, served='x"y\\z/m\nn')
    m = samples(Metrics().scrape(db, NOW))
    assert value(m, "cc_proxy_requests_total", account='x"y\\z', model="m\nn", status="200") == 1


def test_no_database_still_answers(db):
    m = samples(Metrics().scrape(None, NOW))
    assert value(m, "cc_proxy_traffic_db_up") == 0 and value(m, "cc_proxy_recorder_up") == 0
    assert value(m, "cc_proxy_active_machines") is None


def test_served_over_http_by_the_dashboard(tmp_path):
    ui = runpy.run_path(str(scripts / "account_ui.py"), run_name="account_ui")
    path = tmp_path / "traffic.db"
    db = sqlite3.connect(path)
    db.executescript(traffic["SCHEMA"])
    flow(db, "1", NOW - time.time())  # now: the dashboard counts from the real clock
    db.commit()
    db.close()
    accounts = tmp_path / "accounts.json"
    accounts.write_text(json.dumps({"accounts": {}, "traffic_db": str(path)}))
    board = ui["Dashboard"](accounts, "http://127.0.0.1:9", Path("/etc/ssl/certs/ca-certificates.crt"))
    server = ThreadingHTTPServer(("127.0.0.1", 0), ui["handler"](board))
    threading.Thread(target=server.serve_forever, daemon=True).start()
    try:
        with urllib.request.urlopen(f"http://127.0.0.1:{server.server_port}/metrics") as response:
            kind, text = response.headers["content-type"], response.read().decode()
    finally:
        server.shutdown()
    assert kind.startswith("text/plain; version=0.0.4")
    m = samples(text)
    assert value(m, "cc_proxy_traffic_db_up") == 1
    assert value(m, "cc_proxy_requests_total", account="a@example.com", model="claude-opus-5-5", status="200") == 1


def test_account_model_cardinality_is_capped(db):
    for i in range(300):
        flow(db, str(i), 60, served=f"account-{i}/model-{i}")
    m = samples(Metrics().scrape(db, NOW))
    request_samples = [(key, v) for (name, key), v in m.items() if name == "cc_proxy_requests_total"]
    assert len(request_samples) == 257
    assert value(m, "cc_proxy_requests_total", account="other", model="other", status="200") == 44
    assert sum(v for _, v in request_samples) == 300


def test_new_flow_can_finish_after_the_bootstrap_window(db):
    flow(db, "1", 60)
    metrics = Metrics()
    metrics.scrape(db, NOW)
    flow(db, "late", 3600)  # a long-running call only just recorded: rowid, not started, is the cursor
    m = samples(metrics.scrape(db, NOW))
    assert value(m, "cc_proxy_requests_total", account="a@example.com", model="claude-opus-5-5", status="200") == 2


def test_pruning_does_not_replay_retained_rows(db):
    flow(db, "retained", 60)
    flow(db, "late", 30)
    metrics = Metrics()
    metrics.scrape(db, NOW)
    db.execute("DELETE FROM flows WHERE id = 'late'")
    metrics.scrape(db, NOW)
    m = samples(metrics.scrape(db, NOW))
    assert value(m, "cc_proxy_requests_total", account="a@example.com", model="claude-opus-5-5", status="200") == 2


def test_cache_writes_refusals_cost_and_duration(db):
    flow(db, "1", 60, duration=11.0, tokens=(1_000_000, 0, 0))
    db.execute("UPDATE flows SET cache_write_tokens = 400000, cache_write_1h_tokens = 0, stop_reason = 'refusal'")
    flow(db, "2", 60, served="codex/gpt-6.1-sol", tokens=(10, 0, 20))  # no Anthropic price: no cost
    db.execute("UPDATE flows SET cache_write_tokens = 0, stop_reason = 'end_turn' WHERE id = '2'")
    flow(db, "3", 60, served="b@example.com/claude-opus-5-5")  # no cache writes or stop reason recorded
    m = samples(Metrics().scrape(db, NOW))
    b = {"account": "b@example.com", "model": "claude-opus-5-5"}
    assert value(m, "cc_proxy_refusals_total", **b) is None, "no stop reason recorded: unknown, not zero"
    assert value(m, "cc_proxy_cost_usd_total", **b) is None, "partly reported usage is not priced"
    a = {"account": "a@example.com", "model": "claude-opus-5-5"}
    assert value(m, "cc_proxy_tokens_total", **a, type="cache_write") == 400000
    assert value(m, "cc_proxy_tokens_total", **b, type="cache_write") is None
    assert value(m, "cc_proxy_refusals_total", **a) == 1
    assert value(m, "cc_proxy_refusals_total", account="codex", model="gpt-6.1-sol") == 0
    rates = runpy.run_path(str(scripts / "account_key_spend.py"))["price"]("claude-opus-5-5")
    expected = (600_000 * rates["input"] + 400_000 * rates["cache_write_5m"]) / 1e6
    assert value(m, "cc_proxy_cost_usd_total", **a) == pytest.approx(expected)
    assert value(m, "cc_proxy_cost_usd_total", account="codex", model="gpt-6.1-sol") is None
    assert value(m, "cc_proxy_request_duration_seconds_bucket", **a, le="10") == 0
    assert value(m, "cc_proxy_request_duration_seconds_bucket", **a, le="20") == 1


def test_standing_renders_what_the_accounts_view_shows():
    standing = runpy.run_path(str(scripts / "account_metrics.py"))["standing"]
    accounts = [{"alias": "a@example.com", "spend_usd": None, "usage": {
                    "five_hour": {"utilization": 48.0, "resets_at": "1970-01-12T13:46:40+00:00"},
                    "seven_day": {"utilization": 99.0, "resets_at": None}}},
                {"alias": "key", "kind": "api_key", "usage": {}, "spend_usd": 12.5}]
    cfg = {"accounts": {"a@example.com": 1, "b@example.com": 2}, "api_key_accounts": {"key": {}},
           "disabled": ["b@example.com"], "failover_at": {"a@example.com": 90}, "max_budget_usd": {"key": 180}}
    quota = {"codex": {"windows": [{"label": "Weekly", "used": 8.0, "limit": 100, "unit": "%",
                                    "resets_at": "1970-01-12T13:46:40Z"}]},
             "kimi": {"windows": [], "currency": "credits", "balances": {"available": 3, "cash": None}},
             "agy": {"error": "agy quota: TimeoutError"}, "cursor-cli": None}
    m = samples(standing(accounts, cfg, quota, 1024, 2048, True))
    assert value(m, "cc_proxy_account_usage_percent", account="a@example.com", window="five_hour") == 48
    assert value(m, "cc_proxy_account_usage_reset_timestamp_seconds", account="a@example.com", window="five_hour") == NOW
    assert value(m, "cc_proxy_account_usage_reset_timestamp_seconds", account="a@example.com", window="seven_day") is None
    assert value(m, "cc_proxy_account_usage_percent", account="b@example.com", window="five_hour") is None, "not read yet"
    assert value(m, "cc_proxy_account_disabled", account="b@example.com") == 1
    assert value(m, "cc_proxy_account_disabled", account="key") == 0
    assert value(m, "cc_proxy_account_failover_at_percent", account="a@example.com") == 90
    assert value(m, "cc_proxy_account_budget_usd", account="key") == 180
    assert value(m, "cc_proxy_account_month_spend_usd", account="key") == 12.5
    assert value(m, "cc_proxy_account_month_spend_usd", account="a@example.com") is None, "unknown, not zero"
    weekly = {"provider": "codex", "window": "Weekly", "unit": "%"}
    assert (value(m, "cc_proxy_provider_quota_used", **weekly), value(m, "cc_proxy_provider_quota_limit", **weekly)) == (8, 100)
    assert value(m, "cc_proxy_provider_quota_reset_timestamp_seconds", **weekly) == NOW
    assert value(m, "cc_proxy_provider_balance", provider="kimi", balance="available", currency="credits") == 3
    assert value(m, "cc_proxy_provider_balance", provider="kimi", balance="cash", currency="credits") is None
    assert (value(m, "cc_proxy_traffic_db_bytes"), value(m, "cc_proxy_traffic_disk_free_bytes")) == (1024, 2048)
    assert value(m, "cc_proxy_router_up") == 1
    # A reader that knows the vendor account adds its plan as a label; a failed or absent plan is left out, never a
    # made-up tier. The email is NOT a label: no personal data, and this exporter has no free-text labels.
    assert "cc_proxy_provider_plan" not in m, "no snapshot carried an account, so the family is absent"


def test_standing_renders_a_vendor_account_plan_without_its_email():
    standing = runpy.run_path(str(scripts / "account_metrics.py"))["standing"]
    account = {"email": "user@example.com", "plan": "free-tier", "plan_name": "Antigravity", "paid_tier": "g1-pro-tier",
               "workspace": False, "signed_in": True}
    quota = {"agy": {"windows": [], "account": account}, "agy-api": {"windows": [], "account": account},
             "kimi": {"windows": [], "account": {**account, "email": "other@example.com", "plan": None}}}
    text = standing([], {"accounts": {}}, quota, None, None, True)
    m = samples(text)
    assert value(m, "cc_proxy_provider_plan", provider="agy", plan="free-tier") == 1
    assert value(m, "cc_proxy_provider_plan", provider="agy-api", plan="free-tier") == 1, "both backends on one session"
    assert value(m, "cc_proxy_provider_plan", provider="kimi") is None, "an unread plan is unknown, not a tier"
    assert "@example.com" not in text, "the account's email never becomes a label"
    assert value(m, "cc_proxy_provider_signed_in", provider="agy") == 1
    assert value(m, "cc_proxy_provider_signed_in", provider="kimi") == 1, "confirmed signed in even with its plan unread"
    assert value(m, "cc_proxy_provider_signed_in", provider="codex") is None, "no reader confirmed it: absent, not 0"


def test_a_plan_label_is_only_ever_a_known_tier():
    # A Prometheus label may be anything the vendor sends: an email, a number, a list. Only the known tier ids
    # become labels; the rest are dropped here (the dashboard still shows them), and nothing raises.
    standing = runpy.run_path(str(scripts / "account_metrics.py"))["standing"]
    tiers = runpy.run_path(str(scripts / "account_agy_quota.py"))["TIERS"]
    odd = ["someone@example.com", 42, ["g1-pro-tier"], "", None, "free-tier ", "FREE-TIER", {"id": "free-tier"}, "a" * 500]
    quota = {f"p{i}": {"windows": [], "account": {"email": None, "plan": plan}} for i, plan in enumerate(odd)}
    quota.update({f"t{i}": {"windows": [], "account": {"email": None, "plan": tier}} for i, tier in enumerate(tiers)})
    text = standing([], {"accounts": {}}, quota, None, None, True)
    m = samples(text)
    labels = sorted(dict(labels)["plan"] for name, labels in m if name == "cc_proxy_provider_plan")
    assert labels == sorted(tiers), "exactly the known tiers, nothing else"
    assert "someone@" not in text and "42" not in text.replace("42px", "") and "FREE-TIER" not in text
    assert not any(value(m, "cc_proxy_provider_signed_in", provider=f"p{i}") for i in range(len(odd))), "no confirmation"


def test_signed_in_is_only_confirmed_true_never_just_an_email():
    # A stored email proves nothing: the CLI can report the same session signed out, and a lapsed token or a
    # failed read says nothing either way. Only the reader's explicit True counts.
    standing = runpy.run_path(str(scripts / "account_metrics.py"))["standing"]
    quota = {"a": {"windows": [], "account": {"email": "a@example.com", "signed_in": False}},
             "b": {"windows": [], "account": {"email": "b@example.com", "signed_in": None}},
             "c": {"windows": [], "account": {"email": "c@example.com"}},
             "d": {"windows": [], "account": {"email": "d@example.com", "signed_in": 1}},
             "e": {"windows": [], "account": {"email": "e@example.com", "signed_in": True}}}
    m = samples(standing([], {"accounts": {}}, quota, None, None, True))
    for provider in "abcd":
        assert value(m, "cc_proxy_provider_signed_in", provider=provider) is None, provider
    assert value(m, "cc_proxy_provider_signed_in", provider="e") == 1


def test_an_unreadable_reset_time_never_takes_the_scrape_down():
    # A numeric reset time from the CLI reached fromisoformat and raised TypeError through the whole /metrics scrape.
    standing = runpy.run_path(str(scripts / "account_metrics.py"))["standing"]
    bad = [42, 1.5, True, ["2026-12-21T00:00:00Z"], {"t": 1}, "not a date", "2026-13-45T99:99:99Z", "", 10 ** 20]
    quota = {f"p{i}": {"windows": [{"label": "W", "used": 1, "limit": 100, "unit": "%", "resets_at": value}]}
             for i, value in enumerate(bad)}
    quota["ok"] = {"windows": [{"label": "W", "used": 1, "limit": 100, "unit": "%", "resets_at": "1970-01-12T13:46:40Z"}]}
    text = standing([], {"accounts": {}}, quota, 1024, 2048, True)  # no exception
    m = samples(text)
    for i in range(len(bad)):
        assert value(m, "cc_proxy_provider_quota_reset_timestamp_seconds", provider=f"p{i}", window="W", unit="%") is None
    assert value(m, "cc_proxy_provider_quota_reset_timestamp_seconds", provider="ok", window="W", unit="%") == NOW
    assert value(m, "cc_proxy_provider_quota_used", provider="p0", window="W", unit="%") == 1, "the rest of that window survives"
    assert (value(m, "cc_proxy_traffic_db_bytes"), value(m, "cc_proxy_router_up")) == (1024, 1)


def test_dashboard_metrics_use_cached_account_reads(tmp_path):
    ui = runpy.run_path(str(scripts / "account_ui.py"), run_name="account_ui")
    accounts = tmp_path / "accounts.json"
    accounts.write_text(json.dumps({"accounts": {"a@example.com": 1}}))
    board = ui["Dashboard"](accounts, "http://127.0.0.1:9", Path("/etc/ssl/certs/ca-certificates.crt"))
    reads, release = [], threading.Event()

    def account(alias, slot, cfg):
        release.wait(10)
        reads.append(alias)
        return {"alias": alias, "usage": {"seven_day": {"utilization": 60.0, "resets_at": None}}, "spend_usd": None}

    board.account = account
    board.provider_quota = dict
    first = samples(board.prometheus().decode())
    assert value(first, "cc_proxy_account_usage_percent", account="a@example.com", window="seven_day") is None, \
        "a scrape never waits for the read"
    release.set()
    board.state_jobs[("account", "a@example.com")].result()
    second = samples(board.prometheus().decode())
    assert value(second, "cc_proxy_account_usage_percent", account="a@example.com", window="seven_day") == 60
    assert value(second, "cc_proxy_router_up") == 0
    board.prometheus()
    assert reads == ["a@example.com"], "fresh cached value: no re-read"
