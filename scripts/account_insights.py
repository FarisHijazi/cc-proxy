"""Shared traffic readings: who answered, per-account speeds (dashboard and the "fastest" balance strategy) and the
recorder's `live` snapshot (account_metrics.py). Derived from rows account_traffic.py already writes (`flows`).
A metric with no samples is None (unknown), never zero, and a stale snapshot has no live counts.
"""

import json
import math
import time

ACTIVE_S = 15 * 60  # a session or machine with a model call this recent counts as active
LIVE_STALE_S = 30  # the writer refreshes `live` every 5 s; older means the recorder is not running
MIN_GENERATION_S = 0.05  # shorter streams give meaningless tokens/s


def account_of(served_by, placeholder):
    """Who answered: the served-by prefix (a Claude login or a backend), else the session's own alias."""
    return (served_by or "").split("/")[0] or (placeholder or "").removeprefix("proxy-account-").split("+")[0] or "unknown"


def model_of(served_by, requested):
    return served_by.split("/", 1)[1] if served_by and "/" in served_by else (requested or "unknown")


def base_model(model):
    return (model or "").removesuffix("[1m]")


def percentile(values, q):
    if not values:
        return None
    ordered = sorted(values)  # nearest rank
    return ordered[max(0, math.ceil(q * len(ordered)) - 1)]


def live_snapshot(db, now):
    """The recorder's latest connection and in-flight snapshot, or None when missing or stale."""
    try:
        row = db.execute("SELECT at, body FROM live WHERE name = 'now'").fetchone()
        body = json.loads(row[1]) if row else None
    except Exception:  # noqa: BLE001 - a database from before `live` existed, or an unreadable row
        return None
    if not row or now - row[0] > LIVE_STALE_S:
        return None
    return {"at": row[0], "connections": body.get("connections", []), "inflight": body.get("inflight", []),
            "dropped": body.get("dropped"), "queued": body.get("queued")}


# Options of the "fastest" balance strategy (accounts file "balance"), checked by account_inject.py and account_ui.py.
SPEED_METRICS = ("tps", "ttft")
SPEED_WINDOW_MINUTES = 60
MAX_SPEED_WINDOW_MINUTES = 24 * 60


def speed_options(balance):
    """The balance's ("metric", "window_minutes"), defaults filled in; ValueError on a bad value."""
    metric = balance.get("metric", "tps")
    window = balance.get("window_minutes", SPEED_WINDOW_MINUTES)
    if metric not in SPEED_METRICS:
        raise ValueError("balance.metric must be tps or ttft")
    if isinstance(window, bool) or not isinstance(window, int) or not 1 <= window <= MAX_SPEED_WINDOW_MINUTES:
        raise ValueError(f"balance.window_minutes must be a whole number from 1 to {MAX_SPEED_WINDOW_MINUTES}")
    return metric, window


def speed_stat(ttft, tps):
    return {"tps": percentile(tps, 0.5), "ttft": percentile(ttft, 0.5), "samples": len(ttft)}


def speeds(db, minutes, now=None):
    """Median tokens/s (output tokens / (finished - first_token)) and TTFT (first_token - started) of each answering
    account's successful model calls in the last `minutes`: {account: {"all": stat, "models": {model: stat}}}.
    The ONE speed computation shared by the dashboard and the "fastest" balance strategy. A pair with no sample
    is absent, never zero; a call too short to time has a TTFT but no tokens/s."""
    now = time.time() if now is None else now
    columns = {row[1] for row in db.execute("PRAGMA table_info(flows)")}
    if not {"first_token", "output_tokens"} <= columns:
        return {}
    rows = db.execute(
        "SELECT started, finished, first_token, output_tokens, model, served_by FROM flows INDEXED BY flows_started "
        "WHERE started > ? AND started <= ? AND served_by IS NOT NULL AND first_token IS NOT NULL "
        "AND status BETWEEN 200 AND 299 AND coalesce(url, '') NOT LIKE '%/v1/messages/count_tokens%'",
        (now - minutes * 60, now)).fetchall()
    samples = {}
    for started, finished, first, output, requested, served in rows:
        if not started <= first <= (finished or first):
            continue
        rate = output / (finished - first) if output and finished and finished - first >= MIN_GENERATION_S else None
        for key in ((account_of(served, None), None), (account_of(served, None), base_model(model_of(served, requested)))):
            ttft, tps = samples.setdefault(key, ([], []))
            ttft.append(first - started)
            if rate is not None:
                tps.append(rate)
    result = {}
    for (account, model), values in samples.items():
        entry = result.setdefault(account, {"all": None, "models": {}})
        if model is None:
            entry["all"] = speed_stat(*values)
        else:
            entry["models"][model] = speed_stat(*values)
    return result
