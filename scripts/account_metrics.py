"""Prometheus metrics for the dashboard's /metrics: account_insights.py's numbers as counters, histograms and gauges.

account_traffic.py inserts a flows row once, when its call ends, so rowid only grows and each scrape reads just the
rows added since the last one. Counters and histograms start when this process does, from the last ACTIVE_S of rows
(Prometheus reads that as a counter reset). Gauges come from the recorder's `live` snapshot and the active window;
a stale snapshot leaves the live gauges out (unknown, not zero) and sets cc_proxy_recorder_up to 0.
Labels are bounded on purpose: account, model and status, never a session id or an address.
`standing()` renders what the dashboard's Accounts view shows (subscription usage, ceilings, budgets, month spend,
vendor quota, and a vendor login's plan when its reader knows the account) from values the dashboard already read;
a value not read yet is left out, never zero.
"""

import os
import runpy
import threading
import time
from datetime import datetime
from pathlib import Path

_insights = runpy.run_path(str(Path(__file__).with_name("account_insights.py")), run_name="account_insights")
account_of, model_of, base_model = _insights["account_of"], _insights["model_of"], _insights["base_model"]
live_snapshot, ACTIVE_S, MIN_GENERATION_S = _insights["live_snapshot"], _insights["ACTIVE_S"], _insights["MIN_GENERATION_S"]
_spend = runpy.run_path(str(Path(__file__).with_name("account_key_spend.py")), run_name="account_key_spend")
price, reply_cost = _spend["price"], _spend["reply_cost"]
AGY_TIERS = runpy.run_path(str(Path(__file__).with_name("account_agy_quota.py")), run_name="account_agy_quota")["TIERS"]

TTFT_BUCKETS = (0.25, 0.5, 1, 2, 3, 5, 8, 13, 20, 30, 60)
SPEED_BUCKETS = (5, 10, 20, 30, 50, 75, 100, 150, 200, 300, 500)
DURATION_BUCKETS = (1, 2, 5, 10, 20, 30, 60, 120, 300, 600)
TOKEN_TYPES = ("input", "cache_read", "output", "cache_write")
MAX_PAIRS = 256  # at most this many account/model pairs, plus one overflow pair
OVERFLOW = ("other", "other")


class Histogram:
    def __init__(self, buckets):
        self.buckets, self.counts, self.sum, self.count = buckets, [0] * len(buckets), 0.0, 0

    def observe(self, value):
        for i, bound in enumerate(self.buckets):
            if value <= bound:
                self.counts[i] += 1
        self.sum += value
        self.count += 1


class Metrics:
    def __init__(self):
        self.lock = threading.Lock()
        self.cursor = None  # last flows rowid counted
        self.requests, self.errors, self.fallbacks, self.tokens = {}, {}, {}, {}
        self.refusals, self.cost = {}, {}
        self.ttft, self.speed, self.duration = {}, {}, {}
        self.pairs = set()
        self.sessions, self.machines = {}, {}  # (account, session) / host -> latest started
        self.newest_started = self.wal_bytes = None

    def pair(self, account, model):
        key = (account, model)
        if key in self.pairs:
            return key
        if len(self.pairs) >= MAX_PAIRS:
            return OVERFLOW
        self.pairs.add(key)
        return key

    def scrape(self, db, now=None):
        """The exposition text, after counting rows added since the last scrape. `db` None = no traffic database."""
        now = time.time() if now is None else now
        with self.lock:
            live = None
            if db is not None:
                self.count_new(db, now)
                live = live_snapshot(db, now)
            return render(self, live, now, db is not None)

    def count_new(self, db, now):
        newest = db.execute("SELECT max(rowid) FROM flows").fetchone()[0] or 0
        # Rows land when a call ends, so the newest start is among the last few rowids: never a full scan.
        self.newest_started = db.execute(
            "SELECT max(started) FROM (SELECT started FROM flows ORDER BY rowid DESC LIMIT 256)").fetchone()[0]
        path = next((row[2] for row in db.execute("PRAGMA database_list") if row[1] == "main"), "")
        self.wal_bytes = (os.path.getsize(path + "-wal") if os.path.exists(path + "-wal") else 0) if path else None
        if self.cursor is None:  # first scrape only; retention must never rewind counters
            first = db.execute("SELECT min(rowid) FROM flows INDEXED BY flows_started WHERE started > ?", (now - ACTIVE_S,)).fetchone()[0]
            self.cursor = newest if first is None else first - 1
        columns = {row[1] for row in db.execute("PRAGMA table_info(flows)")}
        optional = lambda name: name if name in columns else "NULL"
        rows = db.execute(
            f"SELECT rowid, started, finished, {optional('first_token')}, session_id, "
            "coalesce(client_host, client_ip, 'unknown'), status, model, served_by, account, "
            f"{optional('stop_reason')}, {optional('cache_write_1h_tokens')}, "
            + ", ".join(optional(f"{kind}_tokens") for kind in TOKEN_TYPES)
            + " FROM flows WHERE rowid > ? AND rowid <= ? "
            "AND model IS NOT NULL AND coalesce(url, '') NOT LIKE '%/v1/messages/count_tokens%'",
            (self.cursor, newest)).fetchall()
        for _, started, finished, first, session, host, status, model, served, placeholder, stop, write_1h, *counts in rows:
            actual = (account_of(served, placeholder), model_of(served, model))
            key = self.pair(*actual)
            code = str(status) if isinstance(status, int) and 100 <= status <= 599 else "none"
            self.requests[key + (code,)] = self.requests.get(key + (code,), 0) + 1
            self.errors[key] = self.errors.get(key, 0) + (status is None or status >= 400)
            self.fallbacks[key] = self.fallbacks.get(key, 0) + (bool(served) and base_model(model) != base_model(actual[1]))
            if stop is not None:  # no structured stop reason: unknown, so a pair with none has no series
                self.refusals[key] = self.refusals.get(key, 0) + (stop == "refusal")
            if counts[0] is not None:
                for kind, value in zip(TOKEN_TYPES, counts):
                    if kind != "cache_write" or value is not None:
                        self.tokens[key + (kind,)] = self.tokens.get(key + (kind,), 0) + (value or 0)
                if status == 200 and None not in counts and price(base_model(actual[1])) is not None:
                    tokens = dict(zip(TOKEN_TYPES, counts), cache_write_1h=write_1h or 0)
                    self.cost[key] = self.cost.get(key, 0) + reply_cost(base_model(actual[1]), tokens)
            if finished:
                self.duration.setdefault(key, Histogram(DURATION_BUCKETS)).observe(finished - started)
            if first:
                self.ttft.setdefault(key, Histogram(TTFT_BUCKETS)).observe(first - started)
                if finished and counts[2] and finished - first >= MIN_GENERATION_S:
                    self.speed.setdefault(key, Histogram(SPEED_BUCKETS)).observe(counts[2] / (finished - first))
            if session:
                self.sessions[(key[0], session)] = max(started, self.sessions.get((key[0], session), 0))
            self.machines[host] = max(started, self.machines.get(host, 0))
        self.cursor = max(self.cursor, newest)
        for seen in (self.sessions, self.machines):
            for name in [name for name, started in seen.items() if now - started > ACTIVE_S]:
                del seen[name]


def labels(names, values):
    escape = lambda v: str(v).replace("\\", "\\\\").replace('"', '\\"').replace("\n", "\\n")
    return "{" + ",".join(f'{n}="{escape(v)}"' for n, v in zip(names, values)) + "}" if names else ""


def family(lines, name, kind, help_text, samples, names=()):
    lines += [f"# HELP {name} {help_text}", f"# TYPE {name} {kind}"]
    lines += [f"{name}{labels(names, key)} {value}" for key, value in sorted(samples.items())]


def histogram(lines, name, help_text, series):
    lines += [f"# HELP {name} {help_text}", f"# TYPE {name} histogram"]
    for key, h in sorted(series.items()):
        for bound, count in zip(h.buckets + ("+Inf",), h.counts + [h.count]):
            lines.append(f"{name}_bucket{labels(('account', 'model', 'le'), key + (bound,))} {count}")
        lines.append(f"{name}_sum{labels(('account', 'model'), key)} {h.sum}")
        lines.append(f"{name}_count{labels(('account', 'model'), key)} {h.count}")


def render(m, live, now, has_db):
    pair = ("account", "model")
    lines = []
    family(lines, "cc_proxy_requests_total", "counter", "Model calls by answering account, model and HTTP status "
           "(none = no reply).", m.requests, pair + ("status",))
    family(lines, "cc_proxy_errors_total", "counter", "Model calls with no reply or a 4xx/5xx status.", m.errors, pair)
    family(lines, "cc_proxy_fallbacks_total", "counter", "Model calls answered by a different model than requested.",
           m.fallbacks, pair)
    family(lines, "cc_proxy_tokens_total", "counter", "Tokens the replies reported, by type (input includes cache "
           "writes; cache_read, output, cache_write).", m.tokens, pair + ("type",))
    family(lines, "cc_proxy_refusals_total", "counter", "Replies that stopped with stop_reason refusal.", m.refusals, pair)
    family(lines, "cc_proxy_cost_usd_total", "counter", "Anthropic API list-price USD of successful replies with a "
           "known price (a subscription's figure is an equivalent, not a bill).", m.cost, pair)
    histogram(lines, "cc_proxy_ttft_seconds", "Time from request to the first streamed token.", m.ttft)
    histogram(lines, "cc_proxy_output_tokens_per_second", "Output tokens per second after the first token.", m.speed)
    histogram(lines, "cc_proxy_request_duration_seconds", "Time from request to the end of the reply.", m.duration)
    active = {(account,): 0 for account, _ in m.errors}
    for account, _ in m.sessions:
        active[(account,)] = active.get((account,), 0) + 1
    family(lines, "cc_proxy_active_sessions", "gauge", f"Sessions with a model call in the last {ACTIVE_S // 60} "
           "minutes, by answering account.", active if has_db else {}, ("account",))
    family(lines, "cc_proxy_active_machines", "gauge", f"Client machines with a model call in the last "
           f"{ACTIVE_S // 60} minutes.", {(): len(m.machines)} if has_db else {})
    family(lines, "cc_proxy_recorder_up", "gauge", "1 when the traffic recorder's live snapshot is fresh.",
           {(): int(live is not None)})
    family(lines, "cc_proxy_traffic_db_up", "gauge", "1 when the traffic database is configured and readable.",
           {(): int(has_db)})
    if has_db and m.newest_started is not None:
        family(lines, "cc_proxy_recorder_newest_flow_timestamp_seconds", "gauge", "Start time of the newest recorded "
               "flow; far behind the clock = the recorder is lagging.", {(): m.newest_started})
    if has_db and m.wal_bytes is not None:
        family(lines, "cc_proxy_traffic_wal_bytes", "gauge", "Size of the traffic database's WAL file.",
               {(): m.wal_bytes})
    if live is not None:
        if live.get("queued") is not None:
            family(lines, "cc_proxy_recorder_queued", "gauge", "Flows waiting for the recorder's writer thread.",
                   {(): live["queued"]})
        if live.get("dropped") is not None:
            family(lines, "cc_proxy_recorder_dropped_total", "counter", "Flows the recorder dropped because its "
                   "queue was full (resets when the proxy restarts).", {(): live["dropped"]})
        inflight = {key: 0 for key in m.errors}  # every pair seen keeps a series, so idle reads 0, not gone
        for call in live["inflight"]:
            served = call.get("served_by")
            key = m.pair(account_of(served, call.get("account")), model_of(served, None))
            inflight[key] = inflight.get(key, 0) + 1
        family(lines, "cc_proxy_inflight", "gauge", "Model calls in flight now (model unknown until the reply "
               "headers).", inflight, pair)
        family(lines, "cc_proxy_open_connections", "gauge", "Client connections open now.",
               {(): len(live["connections"])})
        family(lines, "cc_proxy_connected_client_ips", "gauge", "Distinct client addresses connected now.",
               {(): len({ip for ip in live["connections"] if ip})})
        family(lines, "cc_proxy_live_snapshot_age_seconds", "gauge", "Age of the recorder's live snapshot.",
               {(): round(now - live["at"], 3)})
    return "\n".join(lines) + "\n"


def timestamp(iso):
    # A number raises TypeError here, and an unreadable value must never take the whole scrape down with it.
    try:
        return datetime.fromisoformat(iso).timestamp() if iso else None
    except (AttributeError, TypeError, ValueError, OverflowError, OSError):
        return None


def standing(accounts, cfg, quota, db_bytes, disk_free, router_up):
    """What the Accounts view shows, as gauges. `accounts` are the dashboard's account entries read so far
    (an alias missing from them is not read yet), `quota` its vendor snapshots or None."""
    usage, resets, spend = {}, {}, {}
    for entry in accounts:
        alias = entry.get("alias")
        for window, reading in (entry.get("usage") or {}).items():
            if reading.get("utilization") is not None:
                usage[(alias, window)] = reading["utilization"]
            if timestamp(reading.get("resets_at")) is not None:
                resets[(alias, window)] = timestamp(reading["resets_at"])
        if entry.get("spend_usd") is not None:
            spend[(alias,)] = entry["spend_usd"]
    aliases = [*cfg.get("accounts", {}), *cfg.get("api_key_accounts", {})]
    used, limit, quota_resets, balances = {}, {}, {}, {}
    plans, signed_in = {}, {}
    for provider, snapshot in (quota or {}).items():
        if not isinstance(snapshot, dict):  # a reader with no login returns None
            continue
        for window in snapshot.get("windows") or []:
            key = (provider, window.get("label"), window.get("unit"))
            if window.get("used") is not None:
                used[key] = window["used"]
            if window.get("limit") is not None:
                limit[key] = window["limit"]
            if timestamp(window.get("resets_at")) is not None:
                quota_resets[key] = timestamp(window["resets_at"])
        for name, amount in (snapshot.get("balances") or {}).items():
            if isinstance(amount, (int, float)):
                balances[(provider, name, snapshot.get("currency"))] = amount
        account = snapshot.get("account")
        if isinstance(account, dict):
            # A reader that knows the vendor account (an agy session). The plan becomes a label only when it is
            # one of the known tier ids: vendor text is unbounded, and a label may be anything (an email included).
            # The email is personal and free text, so it never leaves the dashboard.
            if account.get("plan") in AGY_TIERS:
                plans[(provider, account["plan"])] = 1
            if account.get("signed_in") is True:
                signed_in[(provider,)] = 1
    lines = []
    family(lines, "cc_proxy_account_usage_percent", "gauge", "Subscription usage the provider reports, by window "
           "(five_hour, seven_day, ...).", usage, ("account", "window"))
    family(lines, "cc_proxy_account_usage_reset_timestamp_seconds", "gauge", "When that usage window resets.",
           resets, ("account", "window"))
    family(lines, "cc_proxy_account_disabled", "gauge", "1 when the account is disabled in the dashboard.",
           {(a,): int(a in cfg.get("disabled", [])) for a in aliases}, ("account",))
    family(lines, "cc_proxy_account_failover_at_percent", "gauge", "Usage ceiling at which the account leaves the "
           "pool (absent = none).", {(a,): v for a, v in cfg.get("failover_at", {}).items()}, ("account",))
    family(lines, "cc_proxy_account_budget_usd", "gauge", "Max budget per refill (absent = none).",
           {(a,): v for a, v in cfg.get("max_budget_usd", {}).items()}, ("account",))
    family(lines, "cc_proxy_account_month_spend_usd", "gauge", "USD this proxy spent through the alias since its "
           "budget's refill (since the 1st, UTC, without one); read only for keys and budgeted accounts.", spend, ("account",))
    names = ("provider", "window", "unit")
    family(lines, "cc_proxy_provider_quota_used", "gauge", "Vendor quota used, in `unit`.", used, names)
    family(lines, "cc_proxy_provider_quota_limit", "gauge", "Vendor quota limit, in `unit`.", limit, names)
    family(lines, "cc_proxy_provider_quota_reset_timestamp_seconds", "gauge", "When that vendor quota resets.",
           quota_resets, names)
    family(lines, "cc_proxy_provider_balance", "gauge", "Vendor monetary balance.", balances,
           ("provider", "balance", "currency"))
    family(lines, "cc_proxy_provider_plan", "gauge", "1 with the plan a vendor login is on, when its reader knows "
           "the account and the plan is a known tier (anything else is absent).", plans, ("provider", "plan"))
    family(lines, "cc_proxy_provider_signed_in", "gauge", "1 only when a vendor login's reader confirmed the "
           "account is signed in (unknown is absent).", signed_in, ("provider",))
    family(lines, "cc_proxy_traffic_db_bytes", "gauge", "Traffic database size, WAL included.",
           {(): db_bytes} if db_bytes is not None else {})
    family(lines, "cc_proxy_traffic_disk_free_bytes", "gauge", "Free space on the traffic database's disk.",
           {(): disk_free} if disk_free is not None else {})
    family(lines, "cc_proxy_router_up", "gauge", "1 when the proxy listener accepts a connection.", {(): int(router_up)})
    return "\n".join(lines) + "\n"
