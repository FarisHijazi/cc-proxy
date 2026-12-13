#!/usr/bin/env python3
"""cc-proxy dashboard: accounts, live usage, traffic and settings of a --serve proxy.

It edits the proxy's accounts file, which the proxy reloads on its next request, and reads
the traffic database (account_traffic.py). Usage and profiles come through the proxy with
each alias's placeholder, so this process never holds a Claude token. There is no login:
bind it to the same private address as the proxy.
"""

import argparse
import gzip
import hashlib
import json
import os
import re
import runpy
import secrets
import shutil
import socket
import sqlite3
import ssl
import threading
import time
import urllib.request
import zlib
from concurrent.futures import FIRST_COMPLETED, ThreadPoolExecutor, wait
from datetime import datetime, timezone
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path
from urllib.parse import parse_qs, urlsplit

HERE = Path(__file__).resolve().parent
STRATEGIES = ["session", "prefer", "round-robin", "least-sessions", "fastest"]
WINDOWS = ["five_hour", "seven_day", "seven_day_opus", "seven_day_sonnet"]
CACHE_S = 60
STREAM_S = 120  # longest a state stream stays open; a cold 24 h provider rollup takes ~28 s
# Equivalence groups travel in a request header, so keep them small. Defaults come from the router (src/fallback.rs).
OPENAI_VENDORS = ["nvidia", "token-harbor", "zro", "kilo", "openrouter"]
TIER_PROVIDERS = ["anthropic", "codex", "cursor", "kimi", "zai", "minimax", "deepseek", *OPENAI_VENDORS]
MAX_TIERS, MAX_TIER_KEYS, MAX_TIER_BYTES = 24, 16, 8192
TRIGGERS = ["rate_limit", "auth", "server_error", "model_unavailable"]
CHAIN_KEY = re.compile(r"\*|[a-z][a-z0-9._-]{0,63}\*?")
MAX_CHAIN = 64
MAX_ON_REFUSAL = 8
# Same patterns account_inject.py accepts for "session_models" (they become a request header).
SESSION_ID = re.compile(r"[A-Za-z0-9][A-Za-z0-9._:-]{0,127}")
MODEL_ID = re.compile(r"[A-Za-z0-9][A-Za-z0-9._:/@\[\]-]{0,127}")
# The Sessions panel: sessions with inference traffic in this window, newest first, at most this many.
RECENT_SESSION_DAYS = 7
RECENT_SESSION_LIMIT = 50
# The usage view lists at most this many sessions, largest first, over at most 90 days.
USAGE_SESSION_LIMIT = 300
USAGE_MAX_HOURS = 90 * 24
PROVIDERS = ["anthropic", "codex", "cursor", "cursor-cli", "gemini", "kimi", "grok", "zai", "minimax", "deepseek"]
_providers = runpy.run_path(str(HERE / "account_providers.py"), run_name="account_providers")
provider_usage, cursor_card_quota = _providers["provider_usage"], _providers["cursor_card_quota"]
_cursor = runpy.run_path(str(HERE / "account_cursor_quota.py"), run_name="account_cursor_quota")
cursor_quota, cursor_backend_token = _cursor["cursor_quota"], _cursor["backend_token"]
_keyed = runpy.run_path(str(HERE / "account_keyed_quota.py"), run_name="account_keyed_quota")
zai_quota, minimax_quota = _keyed["zai_quota"], _keyed["minimax_quota"]
kimi_quota = runpy.run_path(str(HERE / "account_kimi_quota.py"), run_name="account_kimi_quota")["kimi_quota"]
codex_quota = runpy.run_path(str(HERE / "account_codex_quota.py"), run_name="account_codex_quota")["codex_quota"]
agy_quota = runpy.run_path(str(HERE / "account_agy_quota.py"), run_name="account_agy_quota")["agy_quota"]
grok_quota = runpy.run_path(str(HERE / "account_grok_quota.py"), run_name="account_grok_quota")["grok_quota"]
RemoteLinks = runpy.run_path(str(HERE / "account_remote_links.py"), run_name="account_remote_links")["RemoteLinks"]
_insights = runpy.run_path(str(HERE / "account_insights.py"), run_name="account_insights")
insights, speeds, speed_options = _insights["insights"], _insights["speeds"], _insights["speed_options"]
_metrics = runpy.run_path(str(HERE / "account_metrics.py"), run_name="account_metrics")
Metrics, standing = _metrics["Metrics"], _metrics["standing"]
INSIGHTS_CACHE_S = 10
INSIGHTS_MAX_HOURS = 24  # a week of rows was measured at 48 s cold on the live 18 GB database
MCPRelay = runpy.run_path(str(HERE / "account_mcp_relay.py"), run_name="account_mcp_relay")["MCPRelay"]
LINKS_CACHE_S = 60
# Three blocking calls to Cursor per read, so read it less often than usage.
QUOTA_CACHE_S = 300
PROVIDER_USAGE_CACHE_S = 300  # a 24 h rollup: 28 s cold on the live 51 GB database
# Scrapes keep account usage and spend at most this old, without polling Anthropic as often as an open dashboard.
METRICS_CACHE_S = 300


def checked_tiers(tiers):
    """Ordered equivalence groups [{name, match: [keys], models: {provider: id}}]; empty means the router defaults."""
    if not isinstance(tiers, list) or len(tiers) > MAX_TIERS:
        raise ValueError(f"fallback.tiers is a list of at most {MAX_TIERS} groups")
    result, names, keys = [], set(), set()
    for tier in tiers:
        if not isinstance(tier, dict) or set(tier) != {"name", "match", "models"}:
            raise ValueError("each tier needs exactly name, match and models")
        name, match, models = tier["name"], tier["match"], tier["models"]
        if not isinstance(name, str) or not 0 < len(name.strip()) <= 64:
            raise ValueError("tier name must be 1 to 64 characters")
        if not isinstance(match, list) or not 0 < len(match) <= MAX_TIER_KEYS or not all(
                isinstance(k, str) and 0 < len(k.strip()) <= 64 for k in match):
            raise ValueError(f"tier {name!r} needs 1 to {MAX_TIER_KEYS} match keys of 1 to 64 characters")
        if not isinstance(models, dict) or not models or not set(models) <= set(TIER_PROVIDERS) or not all(
                isinstance(m, str) and MODEL_ID.fullmatch(m.strip()) for m in models.values()):
            raise ValueError(f"tier {name!r} needs model ids for {', '.join(TIER_PROVIDERS)}")
        if "anthropic" in models and not re.fullmatch(r"claude-[A-Za-z0-9][A-Za-z0-9._-]*", models["anthropic"].strip()):
            raise ValueError("Claude equivalents need a full claude-* model id without [1m]; native aliases are expanded by Claude Code")
        if any(p in OPENAI_VENDORS and not m.strip().startswith(p + "/") for p, m in models.items()):
            raise ValueError(f"tier {name!r}: a vendor's model is its full <vendor>/<model> id")
        name, match = name.strip(), [k.strip() for k in match]
        if name.lower() in names:
            raise ValueError(f"duplicate tier name {name!r}")
        for key in match:
            if key.lower() in keys:
                raise ValueError(f"match key {key!r} appears in two tiers or twice")
            keys.add(key.lower())
        names.add(name.lower())
        result.append({"name": name, "match": match, "models": {p: m.strip() for p, m in models.items()}})
    if len(json.dumps(result)) > MAX_TIER_BYTES:
        raise ValueError(f"fallback.tiers is larger than {MAX_TIER_BYTES} bytes")
    return result


def checked_fallback(fallback, current=None):
    """The accounts file's "fallback" section, validated; None removes it (router defaults)."""
    if fallback is None:
        return None
    chains, on, threshold = fallback.get("chains", {}), fallback.get("on", {}), fallback.get("threshold")
    if not isinstance(chains, dict) or not all(
            isinstance(f, str) and CHAIN_KEY.fullmatch(f) and isinstance(t, list) and len(t) <= MAX_CHAIN
            and all(isinstance(x, str) and MODEL_ID.fullmatch(x.strip()) for x in t) for f, t in chains.items()):
        raise ValueError(f"fallback.chains maps \"*\", a model family or a model id (`prefix*` glob) to at most {MAX_CHAIN} targets: "
                         "accounts, accounts:N, a provider name or a model id")
    if not set(on) <= set(TRIGGERS) or not all(isinstance(v, bool) for v in on.values()):
        raise ValueError(f"fallback.on takes true/false for {', '.join(TRIGGERS)}")
    if threshold is not None and (isinstance(threshold, bool) or not isinstance(threshold, (int, float))
                                  or not 0 < threshold <= 100):
        raise ValueError("fallback.threshold must be a percentage from 1 to 100, or empty")
    result = {"chains": {f: [x.strip() for x in t] for f, t in chains.items()}, "on": dict(on)}
    tiers = checked_tiers(fallback["tiers"]) if "tiers" in fallback else (current or {}).get("tiers")
    if tiers:
        result["tiers"] = tiers
    on_refusal = fallback["on_refusal"] if "on_refusal" in fallback else (current or {}).get("on_refusal")
    if on_refusal is not None and (not isinstance(on_refusal, list) or len(on_refusal) > MAX_ON_REFUSAL or not all(
            isinstance(m, str) and MODEL_ID.fullmatch(m.strip()) for m in on_refusal)):
        raise ValueError(f"fallback.on_refusal is a list of at most {MAX_ON_REFUSAL} model ids")
    if on_refusal:
        result["on_refusal"] = [m.strip() for m in on_refusal]
    if threshold is not None:
        result["threshold"] = threshold
    return result


def checked_failover_at(current, change, aliases):
    """Apply {subscription alias: utilization % from 1 to 100, or None to clear} to "failover_at"."""
    if not isinstance(change, dict):
        raise TypeError("failover_at maps account aliases to a percentage or null")
    result = {a: p for a, p in current.items() if a in aliases}
    for alias, pct in change.items():
        if alias not in aliases:
            raise ValueError(f"failover_at names {alias!r}, which is not a Claude subscription account")
        if pct is None:
            result.pop(alias, None)
        elif not isinstance(pct, bool) and isinstance(pct, (int, float)) and 1 <= pct <= 100:
            result[alias] = pct
        else:
            raise ValueError("failover_at must be a utilization percentage from 1 to 100, or null")
    return result


def checked_max_budget(current, change, aliases):
    """Apply {account or key alias: positive USD per refill, or None to clear} to "max_budget_usd"."""
    if not isinstance(change, dict):
        raise TypeError("max_budget_usd maps account aliases to a USD amount or null")
    result = {a: usd for a, usd in current.items() if a in aliases}
    for alias, usd in change.items():
        if alias not in aliases:
            raise ValueError(f"max_budget_usd names {alias!r}, which is not an account")
        if usd is None:
            result.pop(alias, None)
        elif not isinstance(usd, bool) and isinstance(usd, (int, float)) and 0 < usd < 1e9:
            result[alias] = usd
        else:
            raise ValueError("max_budget_usd must be a positive USD amount, or null")
    return result


def checked_session_models(current, change):
    """Apply {session id: model id, or None to clear} to the "session_models" mapping."""
    if not isinstance(change, dict):
        raise TypeError("session_models maps session ids to a model id or null")
    result = dict(current)
    for session, model in change.items():
        if not isinstance(session, str) or not SESSION_ID.fullmatch(session):
            raise ValueError(f"invalid session id {session!r}")
        if model is None:
            result.pop(session, None)
        elif isinstance(model, str) and MODEL_ID.fullmatch(model.strip()):
            result[session] = model.strip()
        else:
            raise ValueError(f"invalid model id {model!r}")
    return result


COLUMNS = "id, started, client_host, client_ip, client_user, cwd, launch_cwd, account, served_by, model, status, method, url"


def key_hash(key):
    """Same digest account_inject.py checks issued keys against."""
    return hashlib.sha256(key.encode()).hexdigest()


def checked_api_keys(current, change):
    """Apply {"create": name} or {"revoke": id}; returns (keys, new plaintext key or None)."""
    if not isinstance(change, dict) or len(change) != 1 or not {"create", "revoke"} & set(change):
        raise ValueError('api_keys takes {"create": name} or {"revoke": id}')
    if "revoke" in change:
        kept = [k for k in current if k["id"] != change["revoke"]]
        if len(kept) == len(current):
            raise ValueError("no such API key")
        return kept, None
    name = change["create"]
    if not isinstance(name, str) or not 0 < len(name.strip()) <= 64:
        raise ValueError("an API key needs a name of 1 to 64 characters")
    key = "ccp-" + secrets.token_urlsafe(32)
    digest = key_hash(key)
    entry = {"id": digest[:12], "name": name.strip(), "sha256": digest, "prefix": key[:8],
             "created": datetime.now(timezone.utc).isoformat(timespec="seconds")}
    return [*current, entry], key


def inference_only(error):
    """A `claude setup-token` may only call the model, so usage and profile answer 401/403."""
    return bool(error) and ("401" in error or "403" in error)


def reply_usage(headers):
    """Usage windows from the rate-limit headers Anthropic sends with every reply."""
    h = {k.lower(): v for k, v in headers}
    windows = {}
    for name, key in (("five_hour", "5h"), ("seven_day", "7d")):
        used = h.get(f"anthropic-ratelimit-unified-{key}-utilization")
        if used is not None:
            reset = h.get(f"anthropic-ratelimit-unified-{key}-reset")
            windows[name] = {
                "utilization": round(float(used) * 100, 6),  # as account_inject.py rounds it
                "resets_at": datetime.fromtimestamp(int(reset), timezone.utc).isoformat() if reset else None,
            }
    return windows


def alias_of(placeholder):
    return (placeholder or "").removeprefix("proxy-account-").split("+")[0] or None


def usage_size(entry):
    return sum(entry["tokens"].values()), entry["requests"]


_spend = runpy.run_path(str(Path(__file__).with_name("account_key_spend.py")))
spend_since, month_start, answered_identities = _spend["spend_since"], _spend["month_start"], _spend["answered_identities"]


def private_write(path, data):
    """Replace `path` with a file that is private from its first byte: it may hold a Console API key."""
    tmp = path.with_name(path.name + ".ui-tmp")
    tmp.unlink(missing_ok=True)
    with os.fdopen(os.open(tmp, os.O_WRONLY | os.O_CREAT | os.O_EXCL, 0o600), "wb") as out:
        out.write(data)
    tmp.replace(path)


class Dashboard:
    def __init__(self, accounts_file, proxy, ca, hq=None, hq_public=None, api_base=None):
        self.accounts_file = accounts_file
        self.api_base = api_base
        self.links = RemoteLinks(hq, hq_public or hq) if hq else None
        self.links_lock, self.links_at, self.links_result = threading.Lock(), 0, ({}, None)
        self.proxy = urlsplit(proxy)
        self.opener = urllib.request.build_opener(
            urllib.request.ProxyHandler({"https": proxy}),
            urllib.request.HTTPSHandler(context=ssl.create_default_context(cafile=str(ca))),
        )
        self.cache = {}
        self.insights_lock = threading.Lock()
        self.metrics = Metrics()
        self.state_lock = threading.Lock()
        self.state_jobs = {}
        self.state_pool = ThreadPoolExecutor(8, thread_name_prefix="dashboard-state")
        self.restored = runpy.run_path(str(HERE / "claude-traffic"), run_name="claude_traffic")["restored"]

    def config(self):
        return json.loads(self.accounts_file.read_text())

    def fetch(self, alias, path):
        hit = self.cache.get((alias, path))
        if hit and time.time() - hit[0] < CACHE_S:
            return hit[1]
        request = urllib.request.Request(
            "https://api.anthropic.com" + path,
            headers={"Authorization": f"Bearer proxy-account-{alias}", "anthropic-beta": "oauth-2025-04-20"},
        )
        try:
            with self.opener.open(request, timeout=20) as response:
                value = json.load(response)
        except Exception as error:  # noqa: BLE001 - shown on that account's card
            value = {"error": str(error)[:200]}
        self.cache[(alias, path)] = (time.time(), value)
        return value

    def providers(self):
        """Each backend and the model ids the router lists for it; it lists only signed-in backends."""
        hit = self.cache.get("models")
        if not hit or time.time() - hit[0] >= CACHE_S:
            try:
                # The --serve proxy sends every api.anthropic.com path, this one included, to the router.
                with self.opener.open("https://api.anthropic.com/v1/models", timeout=10) as response:
                    body = json.load(response)
                listed = (body["data"], body.get("fallback_defaults"), body.get("provider_catalog", {}))
            except Exception:  # noqa: BLE001 - shown as "router unreachable"
                listed = None
            hit = self.cache["models"] = (time.time(), listed)
        models = {name: [] for name in PROVIDERS}
        for entry in hit[1][0] if hit[1] else []:
            model, _, legacy_provider = entry.get("display_name", "").rpartition(" (")
            provider = entry.get("provider") or legacy_provider.rstrip(")")
            models.setdefault(provider, []).append(entry.get("id") or model)
        return {"reachable": hit[1] is not None, "models": models, "fallback_defaults": hit[1][1] if hit[1] else None,
                "catalog": hit[1][2] if hit[1] else {}}

    def last_reply(self, alias, cfg):
        db = self.database(cfg)
        try:
            rows = [db.execute(
                "SELECT started, response_headers FROM flows WHERE status = 200 AND served_by IS NOT NULL "
                "AND served_by = ? COLLATE NOCASE AND response_headers LIKE '%ratelimit-unified%' ORDER BY started DESC LIMIT 1",
                (identity,),
            ).fetchone() for identity in answered_identities(db, alias)] if db else []
            row = max(filter(None, rows), default=None)
            return (reply_usage(json.loads(row[1])), row[0]) if row else ({}, None)
        finally:
            if db:
                db.close()

    def account(self, alias, slot, cfg):
        usage = self.fetch(alias, "/api/oauth/usage")
        profile = self.fetch(alias, "/api/oauth/profile")
        organization = profile.get("organization") or {}
        error = usage.get("error") or profile.get("error")
        windows = {
            w: {"utilization": usage[w].get("utilization"), "resets_at": usage[w].get("resets_at")}
            for w in WINDOWS
            if isinstance(usage.get(w), dict) and usage[w].get("utilization") is not None
        }
        token_only = inference_only(error)
        usage_at = None
        if not windows:
            windows, usage_at = self.last_reply(alias, cfg)
        return {
            "alias": alias,
            "slot": slot,
            "email": (profile.get("account") or {}).get("email"),
            "plan": (organization.get("organization_type") or "").removeprefix("claude_") or None,
            "usage": windows,
            "usage_at": usage_at,
            "token_only": token_only,
            "error": None if token_only else error,
            "disabled": alias in cfg.get("disabled", []),
            "spend_usd": self.spend(alias, cfg) if alias in cfg.get("max_budget_usd", {}) else None,
            "spend_since": cfg.get("budget_refilled_at", {}).get(alias),
        }

    def spend(self, alias, cfg):
        """USD the proxy spent through the alias since its budget's refill, as "max_budget_usd" counts it, or since
        the 1st (UTC) without one; None (unknown) without a traffic database. Read only for keys and budgeted
        accounts: each read can be a month-long query."""
        db = self.database(cfg)
        try:
            since = cfg.get("budget_refilled_at", {}).get(alias, month_start())
            return round(spend_since(db, alias, since), 4) if db else None
        finally:
            if db:
                db.close()

    def key_account(self, alias, cfg):
        """A Console API key in the pool: shown and switchable like an account, its key never leaves the file."""
        member = cfg["api_key_accounts"][alias]
        return {
            "alias": alias, "kind": "api_key", "slot": None, "email": None, "plan": "api key",
            "preferred": member.get("preferred") is True,
            "usage": {}, "usage_at": None, "token_only": False, "error": None,
            "disabled": alias in cfg.get("disabled", []),
            "spend_usd": self.spend(alias, cfg),
            "spend_since": cfg.get("budget_refilled_at", {}).get(alias),
        }

    def recorded_provider_usage(self, cfg):
        """Each non-Claude backend's last 24 h from the traffic database; None (unknown) without one."""
        hit = self.cache.get("provider_usage")
        if not hit or time.time() - hit[0] >= PROVIDER_USAGE_CACHE_S:
            db = self.database(cfg)
            try:
                value = provider_usage(db, catalog=self.providers().get("catalog"))
            finally:
                if db:
                    db.close()
            hit = self.cache["provider_usage"] = (time.time(), value)
        return hit[1]

    def provider_quota(self):
        """Read-only vendor snapshots. Kimi credit uses the router's endpoint metadata. The Cursor API
        backend shares cursor-agent's snapshot when it borrows that login, else reads its own."""
        base = self.providers().get("catalog", {}).get("kimi", {}).get("balance_base_url")
        hit = self.cache.get("provider_quota")
        if not hit or time.time() - hit[0] >= QUOTA_CACHE_S or hit[2] != base:
            cursor_login = cursor_backend_token()
            readers = {"codex": codex_quota, "cursor-cli": lambda: cursor_card_quota(cursor_quota()),
                       "kimi": lambda: kimi_quota(base_url=base), "agy": agy_quota, "agy-api": agy_quota,
                       "zai": zai_quota, "minimax": minimax_quota, "grok": grok_quota}
            if cursor_login and cursor_login[1] != "cursor-agent":
                readers["cursor"] = lambda: cursor_card_quota(cursor_quota(token=cursor_login[0]))
            with ThreadPoolExecutor(len(readers)) as pool:
                futures = {name: pool.submit(read) for name, read in readers.items()}
            snapshots = {}
            for name, future in futures.items():
                try:
                    snapshots[name] = future.result()
                except Exception as error:  # noqa: BLE001 - optional provider data cannot take down the dashboard
                    snapshots[name] = {"error": f"{name} quota: {type(error).__name__}"}
            if cursor_login and cursor_login[1] == "cursor-agent":
                snapshots["cursor"] = snapshots["cursor-cli"]
            hit = self.cache["provider_quota"] = (time.time(), snapshots, base)
        return hit[1]

    def database(self, cfg):
        path = cfg.get("traffic_db")
        path = Path(path).expanduser() if path else None
        if not path or not path.exists():
            return None
        return sqlite3.connect(f"file:{path}?mode=ro", uri=True)

    def speeds(self, cfg, minutes):
        """Each account's recent tokens/s and TTFT, per model (account_insights.speeds); None without a database."""
        db = self.database(cfg)
        try:
            return speeds(db, minutes) if db else None
        finally:
            if db:
                db.close()

    def state_part(self, key, read, progressive, ttl=CACHE_S):
        """One request-driven refresh per part; stale values stay usable while it runs."""
        with self.state_lock:
            hit = self.cache.get(("state", key))
            job = self.state_jobs.get(key)
            if job is None and (hit is None or time.time() - hit[0] >= ttl):
                job = self.state_jobs[key] = self.state_pool.submit(read)
        if job is not None and (not progressive or job.done()):
            try:
                value = job.result()
            except Exception as error:  # noqa: BLE001 - isolate optional account/vendor failures
                value = {"error": type(error).__name__}
            with self.state_lock:
                if self.state_jobs.get(key) is job:
                    hit = self.cache[("state", key)] = (time.time(), value)
                    del self.state_jobs[key]
                else:
                    hit = self.cache.get(("state", key))
        return (hit[1] if hit else None), hit is None

    def state(self, progressive=False):
        cfg = self.config()
        pending = []

        def part(key, read, ttl=CACHE_S):
            value, loading = self.state_part(key, read, progressive, ttl)
            if loading:
                pending.append(str(key))
            return value

        listed = part("providers", self.providers)
        providers = {"reachable": None if listed is None else False, "models": {}, "catalog": {},
                     "fallback_defaults": None, **(listed or {}), "loading": listed is None}
        try:
            window = speed_options(cfg.get("balance", {}))[1]
        except ValueError:  # a hand-edited bad balance must not take the whole dashboard down
            window = 60
        measured = part(("speeds", cfg.get("traffic_db"), window), lambda: self.speeds(cfg, window), INSIGHTS_CACHE_S)
        accounts = []
        for alias, slot in cfg["accounts"].items():
            value = part(("account", alias), lambda a=alias, s=slot: self.account(a, s, cfg))
            accounts.append({"alias": alias, "slot": slot, "usage": {}, "spend_usd": None, "loading": value is None,
                             **(value or {}), "disabled": alias in cfg.get("disabled", [])})
        for alias, member in cfg.get("api_key_accounts", {}).items():
            value = part(("key", alias), lambda a=alias: self.key_account(a, cfg))
            accounts.append({"alias": alias, "kind": "api_key", "usage": {}, "spend_usd": None,
                             "loading": value is None, **(value or {}),
                             "preferred": member.get("preferred") is True, "disabled": alias in cfg.get("disabled", [])})
        for account in accounts:
            # None = not read yet or no traffic database; a measured account lists only models with samples.
            account["speed"] = None if measured is None or "error" in measured \
                else measured.get(account["alias"], {"all": None, "models": {}})
        if providers.get("loading"):
            quota = recorded = None
            pending += ["quota", "provider_usage"]
        else:
            quota = part("quota", self.provider_quota, QUOTA_CACHE_S)
            recorded = part("provider_usage", lambda: self.recorded_provider_usage(cfg), PROVIDER_USAGE_CACHE_S)
        db_path, db_bytes, disk_free = self.db_size(cfg)
        return {
            "accounts": accounts,
            "main": cfg.get("main"),
            "balance": cfg.get("balance", {"strategy": "session"}),
            "strategies": STRATEGIES,
            "traffic_days": cfg.get("traffic_days"),
            "renamed": cfg.get("renamed", {}),
            "fallback": cfg.get("fallback", {}),
            "failover_at": cfg.get("failover_at", {}),
            "max_budget_usd": cfg.get("max_budget_usd", {}),
            "budget_refilled_at": cfg.get("budget_refilled_at", {}),
            "session_models": cfg.get("session_models", {}),
            "api_base": self.api_base,
            "api_keys": [{k: v for k, v in key.items() if k != "sha256"} for key in cfg.get("api_keys", [])],
            "providers": providers,
            "fallback_defaults": providers["fallback_defaults"],
            "provider_usage": recorded,
            "provider_quota": quota,
            "pending": pending,
            "proxy": {"address": f"{self.proxy.hostname}:{self.proxy.port}", "up": self.proxy_up()},
            "db": {"path": str(db_path) if db_path else None, "bytes": db_bytes, "disk_free": disk_free},
        }

    def state_stream(self, limit_s=STREAM_S):
        """The progressive state, then again each time a part settles, until nothing is pending."""
        end = time.monotonic() + limit_s
        while True:
            state = self.state(progressive=True)
            yield state
            if not state["pending"] or time.monotonic() >= end:
                return
            with self.state_lock:
                jobs = list(self.state_jobs.values())
            if jobs:
                wait(jobs, end - time.monotonic(), FIRST_COMPLETED)
            else:  # another request settled the part between our reads; the next read sees it
                time.sleep(0.2)

    def proxy_up(self):
        try:
            socket.create_connection((self.proxy.hostname, self.proxy.port), 1).close()
            return True
        except OSError:
            return False

    @staticmethod
    def db_size(cfg):
        db_path = Path(cfg["traffic_db"]).expanduser() if cfg.get("traffic_db") else None
        size = sum(p.stat().st_size for p in db_path.parent.glob(db_path.name + "*")) if db_path and db_path.exists() else 0
        return db_path, size, shutil.disk_usage(db_path.parent if db_path else Path.home()).free

    def traffic(self, query):
        db = self.database(self.config())
        if db is None:
            return {"rows": []}
        present = {row[1] for row in db.execute("PRAGMA table_info(flows)")}
        recorded = {"stop_reason", "refusal_category"} <= present
        selected = COLUMNS + (", stop_reason, refusal_category" if recorded
                              else ", NULL AS stop_reason, NULL AS refusal_category")
        where, values = ["1=1"], []
        if query.get("inference"):
            where.append("model IS NOT NULL")
        for text in query.get("q", "").split():
            searchable = ("client_host || ' ' || coalesce(client_user,'') || ' ' || coalesce(cwd,'') || ' ' || "
                          "coalesce(launch_cwd,'') || ' ' || coalesce(account,'') || ' ' || coalesce(served_by,'') || ' ' || "
                          "coalesce(model,'') || ' ' || url || ' ' || coalesce(status,'')")
            if recorded:
                searchable += " || ' ' || coalesce(stop_reason,'') || ' ' || coalesce(refusal_category,'')"
            where.append(f"({searchable}) LIKE ?")
            values.append(f"%{text}%")
        limit = min(int(query.get("limit", 200)), 1000)
        rows = db.execute(f"SELECT {selected} FROM flows WHERE {' AND '.join(where)} ORDER BY started DESC LIMIT ?",
                          [*values, limit]).fetchall()
        names = [*COLUMNS.split(", "), "stop_reason", "refusal_category"]
        return {"rows": [dict(zip(names, row), alias=alias_of(row[7])) for row in rows]}

    def sessions(self):
        """Claude Code sessions seen in recent inference traffic, each with its latest request.
        A row proves only that the session sent traffic then, not that it is still running."""
        cfg = self.config()
        forced = cfg.get("session_models", {})
        db = self.database(cfg)
        present = {row[1] for row in db.execute("PRAGMA table_info(flows)")} if db else set()
        recorded = {"stop_reason", "refusal_category"} <= present
        latest = "stop_reason, refusal_category" if recorded else "NULL, NULL"
        refusals = ("CASE WHEN count(stop_reason) = count(*) THEN sum(stop_reason = 'refusal') END"
                    if recorded else "NULL")
        # SQLite fills the bare columns from the row holding max(started): the latest request.
        query = ("SELECT session_id, max(started), count(*), coalesce(client_host, client_ip), client_user, "
                 f"coalesce(cwd, launch_cwd), model, served_by, status, {latest}, {refusals} FROM flows "
                 "WHERE session_id IS NOT NULL AND model IS NOT NULL AND {} GROUP BY session_id ORDER BY max(started) DESC")
        rows = db.execute(query.format("started > ?") + " LIMIT ?",
                          (time.time() - RECENT_SESSION_DAYS * 86400, RECENT_SESSION_LIMIT)).fetchall() if db else []
        # Overridden sessions outside that list keep their latest activity, or none, so they can be cleared.
        extra = [sid for sid in forced if sid not in {row[0] for row in rows}]
        if db and extra:
            rows += db.execute(query.format(f"session_id IN ({','.join('?' * len(extra))})"), extra).fetchall()
        names = ["session_id", "last_seen", "requests", "host", "user", "cwd", "requested_model", "served_by", "status",
                 "stop_reason", "refusal_category", "refusal_count"]
        sessions = [dict(zip(names, row), forced_model=forced.get(row[0])) for row in rows]
        seen = {row[0] for row in rows}
        sessions += [{"session_id": sid, "forced_model": model, "last_seen": None} for sid, model in forced.items()
                     if sid not in seen]
        links, links_error = self.remote_links(db)
        for session in sessions:
            session["remote"] = links.get(session["session_id"])
        return {"days": RECENT_SESSION_DAYS, "limit": RECENT_SESSION_LIMIT, "traffic_db": db is not None,
                "remote_links": None if self.links is None or db is None else {"error": links_error},
                "sessions": sessions}

    def remote_links(self, db):
        """Remote Control links per session from HQ, at most once a minute; HQ failures stay isolated."""
        if self.links is None or db is None:
            return {}, None
        with self.links_lock:
            if time.time() - self.links_at >= LINKS_CACHE_S:
                try:
                    self.links_result = (self.links(db, RECENT_SESSION_DAYS), None)
                except Exception as error:  # noqa: BLE001 - HQ down must not hide the sessions
                    self.links_result = ({}, f"cchq unreachable: {type(error).__name__}")
                self.links_at = time.time()
            return self.links_result

    def stats(self, hours):
        db = self.database(self.config())
        if db is None:
            return {"hours": hours, "total": 0, "by_account": {}, "by_host": {}, "by_model": {}, "errors": 0, "series": {}}
        since = time.time() - hours * 3600
        rows = db.execute("SELECT started, account, served_by, coalesce(client_host, client_ip), model, status FROM flows "
                          "WHERE started > ? AND model IS NOT NULL", (since,)).fetchall()
        result = {"hours": hours, "total": len(rows), "by_account": {}, "by_host": {}, "by_model": {}, "errors": 0, "series": {}}
        bucket = max(hours * 3600 // 24, 3600)
        for started, account, served_by, host, model, status in rows:
            who = (served_by or "").split("/")[0] or alias_of(account) or "unknown"
            for key, value in (("by_account", who), ("by_host", host or "unknown"), ("by_model", model)):
                result[key][value] = result[key].get(value, 0) + 1
            result["errors"] += bool(status and status >= 400)
            series = result["series"].setdefault(who, [0] * 24)
            series[min(int((started - since) // bucket), 23)] += 1
        return result

    def insights(self, hours, account=None, model=None):
        """Live load, speed and health per account and model (account_insights.py), cached briefly."""
        with self.insights_lock:  # one scan at a time: polls queue behind it and reuse its answer
            hit = self.cache.get(("insights", hours, account, model))
            if hit and time.time() - hit[0] < INSIGHTS_CACHE_S:
                return hit[1]
            db = self.database(self.config())
            if db is None:
                return {"hours": hours, "traffic_db": False}
            try:
                result = insights(db, hours, account=account, model=model)
            finally:
                db.close()
            for key in list(self.cache):
                if key[0] == "insights" and time.time() - self.cache[key][0] >= INSIGHTS_CACHE_S:
                    del self.cache[key]
            self.cache[("insights", hours, account, model)] = (time.time(), result)
            return result

    def prometheus(self):
        """Prometheus text exposition of the same traffic and the Accounts view (account_metrics.py).
        Account parts come from the dashboard's own cache; a scrape never waits for one to be read."""
        cfg = self.config()
        db = self.database(cfg)
        try:
            traffic = self.metrics.scrape(db)
        finally:
            if db is not None:
                db.close()
        cached = lambda key, read, ttl=METRICS_CACHE_S: self.state_part(key, read, True, ttl)[0]
        accounts = [cached(("account", a), lambda a=a, s=s: self.account(a, s, cfg)) for a, s in cfg["accounts"].items()]
        accounts += [cached(("key", a), lambda a=a: self.key_account(a, cfg)) for a in cfg.get("api_key_accounts", {})]
        quota = cached("quota", self.provider_quota, QUOTA_CACHE_S)
        _, db_bytes, disk_free = self.db_size(cfg)
        return (traffic + standing([a for a in accounts if a and "alias" in a], cfg, quota, db_bytes, disk_free,
                                   self.proxy_up())).encode()

    def usage(self, hours):
        """Model calls and reported tokens over `hours`, in total and per machine, session and
        answering account. Tokens are only what replies reported; `tokens_reported` says how many did."""
        db = self.database(self.config())
        result = {"hours": hours, "traffic_db": db is not None, "tokens_recorded": False,
                  "total": None, "by_host": [], "by_session": [], "by_account": [], "by_key": []}
        if db is None:
            return result
        columns = {row[1] for row in db.execute("PRAGMA table_info(flows)")}
        recorded = {"input_tokens", "cache_read_tokens", "output_tokens"} <= columns
        result["tokens_recorded"] = recorded
        counts = ("input_tokens, cache_read_tokens, output_tokens" if recorded else "NULL, NULL, NULL")
        api_key = "api_key" if "api_key" in columns else "NULL"
        rows = db.execute(
            f"SELECT coalesce(client_host, client_ip, 'unknown'), session_id, client_user, coalesce(cwd, launch_cwd), "
            f"served_by, account, started, {api_key}, {counts} FROM flows WHERE started > ? AND model IS NOT NULL "
            "AND coalesce(url, '') NOT LIKE '%/v1/messages/count_tokens%'",
            (time.time() - hours * 3600,)).fetchall()

        def bucket(**fields):
            return {**fields, "requests": 0, "tokens": {"input": 0, "cache_read": 0, "output": 0},
                    "tokens_reported": 0, "first_at": None, "last_at": None}

        def add(entry, started, tokens):
            entry["requests"] += 1
            entry["first_at"] = min(entry["first_at"] or started, started)
            entry["last_at"] = max(entry["last_at"] or started, started)
            if tokens[0] is not None:
                entry["tokens_reported"] += 1
                for key, value in zip(("input", "cache_read", "output"), tokens):
                    entry["tokens"][key] += value or 0

        total, hosts, sessions, accounts, keys = bucket(), {}, {}, {}, {}
        for host, session, user, cwd, served_by, account, started, api_key, *tokens in rows:
            who = (served_by or "").split("/")[0] or alias_of(account) or "unknown"
            add(total, started, tokens)
            add(hosts.setdefault(host, bucket(host=host, session_ids=set())), started, tokens)
            hosts[host]["session_ids"].add(session)
            entry = sessions.setdefault((host, session), bucket(session_id=session, host=host, user=user, cwd=cwd, accounts={}))
            add(entry, started, tokens)
            entry["accounts"][who] = entry["accounts"].get(who, 0) + 1
            add(accounts.setdefault(who, bucket(account=who)), started, tokens)
            key_label = api_key or "Unknown / pre-key"
            add(keys.setdefault(key_label, bucket(api_key=key_label)), started, tokens)
        for entry in hosts.values():
            entry["sessions"] = len(entry.pop("session_ids"))
        total["sessions"] = len({key for key in sessions if key[1] is not None})
        total["hosts"] = len(hosts)
        result.update(total=total, by_host=sorted(hosts.values(), key=usage_size, reverse=True),
                      by_session=sorted(sessions.values(), key=usage_size, reverse=True)[:USAGE_SESSION_LIMIT],
                      by_account=sorted(accounts.values(), key=usage_size, reverse=True),
                      by_key=sorted(keys.values(), key=usage_size, reverse=True))
        return result

    def flow(self, flow_id):
        db = self.database(self.config())
        if db is None:
            return None
        db.row_factory = sqlite3.Row
        row = db.execute("SELECT * FROM flows WHERE id = ?", (flow_id,)).fetchone()
        if row is None:
            return None
        out = {}
        for key in row.keys():
            value = row[key]
            if key.endswith("_body"):
                value = zlib.decompress(value).decode(errors="replace") if value else ""
                if key == "request_body" and '"$blob"' in value:
                    value = json.dumps(self.restored(db, json.loads(value)), ensure_ascii=False, indent=1)
                value = value[:400_000]
            out[key] = value
        out.setdefault("stop_reason", None)
        out.setdefault("refusal_category", None)
        return out

    def update(self, change):
        cfg = self.config()
        aliases = list(cfg["accounts"])
        if "order" in change:
            if sorted(change["order"]) != sorted(aliases):
                raise ValueError("order must list every account once")
            cfg["accounts"] = {a: cfg["accounts"][a] for a in change["order"]}
        if "balance" in change:
            balance = change["balance"]
            if balance.get("strategy") not in STRATEGIES:
                raise ValueError("unknown strategy")
            if balance["strategy"] == "prefer" and balance.get("prefer") not in aliases:
                raise ValueError("prefer must name an account")
            speed_options(balance)
            cfg["balance"] = {k: v for k, v in balance.items() if k in ("strategy", "prefer", "metric", "window_minutes")}
        if "disabled" in change:
            if not set(change["disabled"]) <= {*aliases, *cfg.get("api_key_accounts", {})}:
                raise ValueError("disabled must name accounts")
            cfg["disabled"] = sorted(change["disabled"])
        if "api_key_accounts" in change:
            preferences = change["api_key_accounts"]
            if not isinstance(preferences, dict):
                raise ValueError("api_key_accounts must map existing aliases to a preferred boolean")
            for alias, patch in preferences.items():
                if (alias not in cfg.get("api_key_accounts", {}) or not isinstance(patch, dict)
                        or set(patch) != {"preferred"} or not isinstance(patch["preferred"], bool)):
                    raise ValueError("api_key_accounts may only change an existing key's preferred boolean")
                cfg["api_key_accounts"][alias]["preferred"] = patch["preferred"]
        if "traffic_days" in change:
            days = change["traffic_days"]
            if days is not None and (not isinstance(days, int) or days < 1):
                raise ValueError("traffic_days must be a positive whole number or empty")
            cfg["traffic_days"] = days
        if "failover_at" in change:
            failover_at = checked_failover_at(cfg.get("failover_at", {}), change["failover_at"], aliases)
            if failover_at:
                cfg["failover_at"] = failover_at
            else:
                cfg.pop("failover_at", None)
        refilled = cfg.pop("budget_refilled_at", {})
        was_refilled = dict(refilled)
        if "max_budget_usd" in change:
            old = cfg.get("max_budget_usd", {})
            budgets = checked_max_budget(old, change["max_budget_usd"], {*aliases, *cfg.get("api_key_accounts", {})})
            refilled.update({a: time.time() for a, usd in budgets.items() if old.get(a) != usd})
            if budgets:
                cfg["max_budget_usd"] = budgets
            else:
                cfg.pop("max_budget_usd", None)
        if cfg.get("max_budget_usd"):
            # A budget saved before refills existed keeps counting from the 1st, so its standing does not jump.
            cfg["budget_refilled_at"] = {a: refilled.get(a, month_start()) for a in cfg["max_budget_usd"]}
        if "session_models" in change:
            session_models = checked_session_models(cfg.get("session_models", {}), change["session_models"])
            if session_models:
                cfg["session_models"] = session_models
            else:
                cfg.pop("session_models", None)
        created = None
        if "api_keys" in change:
            keys, created = checked_api_keys(cfg.get("api_keys", []), change["api_keys"])
            if keys:
                cfg["api_keys"] = keys
            else:
                cfg.pop("api_keys", None)
        if "fallback" in change:
            fallback = checked_fallback(change["fallback"], cfg.get("fallback"))
            if fallback is None:
                cfg.pop("fallback", None)
            else:
                cfg["fallback"] = fallback
        private_write(self.accounts_file.with_name(self.accounts_file.name + ".before-ui"),
                      self.accounts_file.read_bytes())
        private_write(self.accounts_file, (json.dumps(cfg, indent=2) + "\n").encode())
        with self.state_lock:
            for alias in {*was_refilled, *cfg.get("budget_refilled_at", {})}:
                if was_refilled.get(alias) != cfg.get("budget_refilled_at", {}).get(alias):
                    for key in (("account", alias), ("key", alias)):
                        self.cache.pop(("state", key), None)
                        self.state_jobs.pop(key, None)
        state = self.state(progressive=True)
        return {**state, "created_key": created} if created else state


def accepts_gzip(header):
    for item in header.lower().split(","):
        coding, *params = item.strip().split(";")
        if coding.strip() != "gzip":
            continue
        try:
            quality = next((float(p.split("=", 1)[1]) for p in params if p.strip().startswith("q=")), 1)
        except ValueError:
            return False
        return quality > 0
    return False


def handler(dashboard, mcp_relay=None):
    class Handler(BaseHTTPRequestHandler):
        def reply(self, status, body, kind="application/json"):
            data = body if isinstance(body, bytes) else json.dumps(body).encode()
            compressed = len(data) > 1024 and accepts_gzip(self.headers.get("Accept-Encoding", ""))
            if compressed:
                data = gzip.compress(data, compresslevel=1)
            self.send_response(status)
            self.send_header("content-type", kind)
            self.send_header("cache-control", "no-store")
            self.send_header("vary", "Accept-Encoding")
            if compressed:
                self.send_header("content-encoding", "gzip")
            if hasattr(self, "started_at"):
                self.send_header("server-timing", f"app;dur={(time.perf_counter() - self.started_at) * 1000:.1f}")
            self.send_header("content-length", str(len(data)))
            self.end_headers()
            self.wfile.write(data)

        def stream_state(self):
            """Server-sent events, one whole progressive state per event, so each card fills as its part settles."""
            states = dashboard.state_stream()
            state = next(states)  # a failure here is still an ordinary error reply
            self.send_response(200)
            self.send_header("content-type", "text/event-stream")
            self.send_header("cache-control", "no-store")
            self.send_header("x-accel-buffering", "no")
            self.end_headers()
            try:
                while True:
                    self.wfile.write(b"data: " + json.dumps(state).encode() + b"\n\n")
                    self.wfile.flush()
                    state = next(states)
            except StopIteration:
                pass
            except (OSError, ValueError, sqlite3.Error):  # the page reads the parts still pending again
                pass

        def do_GET(self):
            self.started_at = time.perf_counter()
            if mcp_relay and mcp_relay.handle(self):
                return
            url = urlsplit(self.path)
            query = {k: v[-1] for k, v in parse_qs(url.query).items()}
            try:
                if url.path == "/":
                    return self.reply(200, (HERE / "account_ui.html").read_bytes(), "text/html; charset=utf-8")
                if url.path == "/pico.css":
                    return self.reply(200, (HERE / "pico.conditional.min.css").read_bytes(), "text/css; charset=utf-8")
                if url.path == "/api/state" and query.get("stream") == "1":
                    return self.stream_state()
                if url.path == "/api/state":
                    return self.reply(200, dashboard.state(progressive=True) if query.get("progressive") == "1" else dashboard.state())
                if url.path == "/api/traffic":
                    return self.reply(200, dashboard.traffic(query))
                if url.path == "/api/sessions":
                    return self.reply(200, dashboard.sessions())
                if url.path == "/api/usage":
                    return self.reply(200, dashboard.usage(min(max(int(query.get("hours", 24)), 1), USAGE_MAX_HOURS)))
                if url.path == "/api/insights":
                    try:
                        hours = float(query.get("hours", 1))
                    except ValueError:
                        return self.reply(400, {"error": "hours must be a number between 1/60 and 24"})
                    if not 1 / 60 <= hours <= INSIGHTS_MAX_HOURS:
                        return self.reply(400, {"error": "hours must be between 1/60 and 24"})
                    return self.reply(200, dashboard.insights(hours, query.get("account"), query.get("model")))
                if url.path == "/metrics":
                    return self.reply(200, dashboard.prometheus(), "text/plain; version=0.0.4; charset=utf-8")
                if url.path == "/api/stats":
                    return self.reply(200, dashboard.stats(int(query.get("hours", 24))))
                if url.path.startswith("/api/flow/"):
                    flow = dashboard.flow(url.path.removeprefix("/api/flow/"))
                    return self.reply(200 if flow else 404, flow or {"error": "no such flow"})
                return self.reply(404, {"error": "not found"})
            except (OSError, ValueError, sqlite3.Error) as error:
                return self.reply(500, {"error": str(error)})

        def do_POST(self):
            if mcp_relay and mcp_relay.handle(self):
                return
            if urlsplit(self.path).path != "/api/config":
                return self.reply(404, {"error": "not found"})
            try:
                change = json.loads(self.rfile.read(int(self.headers.get("content-length", 0))))
                return self.reply(200, dashboard.update(change))
            except (ValueError, KeyError, TypeError) as error:
                return self.reply(400, {"error": str(error)})

        def do_DELETE(self):
            if not (mcp_relay and mcp_relay.handle(self)):
                self.reply(404, {"error": "not found"})

        do_OPTIONS = do_DELETE

        def log_message(self, *_):
            pass

    return Handler


def main():
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument("--listen-host", default="127.0.0.1")
    parser.add_argument("--port", type=int, default=18791)
    parser.add_argument("--accounts-file", type=Path, required=True, help="the --serve proxy's accounts file")
    parser.add_argument("--proxy", required=True, help="the --serve proxy, http://HOST:PORT")
    parser.add_argument("--proxy-ca", type=Path, required=True, help="the --serve proxy's CA certificate")
    parser.add_argument("--hq", help="HQ (cchq) API origin, e.g. http://127.0.0.1:8389, for Remote Control links")
    parser.add_argument("--api-base", help="the --serve proxy's --api-port address, e.g. http://HOST:PORT, shown with new keys")
    parser.add_argument("--hq-public-url", help="HQ's browser URL, e.g. https://hq.example.com (default: --hq)")
    parser.add_argument("--mcp-upstream", help="existing authenticated fleet MCP origin, e.g. http://127.0.0.1:8392; exposes /mcp on this listener")
    args = parser.parse_args()
    dashboard = Dashboard(args.accounts_file.expanduser(), args.proxy, args.proxy_ca.expanduser(), args.hq, args.hq_public_url, args.api_base)
    relay = MCPRelay(args.mcp_upstream) if args.mcp_upstream else None
    server = ThreadingHTTPServer((args.listen_host, args.port), handler(dashboard, relay))
    print(f"cc-proxy dashboard on http://{args.listen_host}:{args.port}", flush=True)
    server.serve_forever()


if __name__ == "__main__":
    main()
