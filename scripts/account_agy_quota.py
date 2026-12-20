"""Antigravity (`agy`) account: model quota, read the way the CLI's `/usage` panel reads it, plus its plan.

While agy's token is live, its `/usage` numbers are read over HTTPS: per model group a five-hour and a weekly
limit from Cloud Code's `retrieveUserQuotaSummary`; a group the summary omits (Gemini on a free account) only
appears per model in `retrieveUserQuota`, as its five-hour bucket. `loadCodeAssist` names the plan
(`currentTier`, with `paidTier` the tier Google would sell next). All are called on daily-cloudcode-pa, the host
agy itself uses, with the access token agy stores in `~/.gemini/antigravity-cli/antigravity-oauth-token` (its file
store, used when no keyring is reachable); the account's email sits beside it as `id_token_email`. The proxy's
`agy-api` backend uses the same login, so its card shows this account.

This file never refreshes or writes the token: the CLI owns the refresh. agy issues access tokens that last an
hour, so a machine where nothing runs agy (a `--serve` host) is always expired; there, and only there, the reader
runs the CLI's own headless `agy usage --json` (agy 1.5.22+), which renews the token under the CLI's lock and is
also the only source of the weekly Gemini limit. Read-only; costs no inference.
"""

import json
import os
import re
import shutil
import subprocess
import tempfile
import time
import urllib.error
import urllib.request
from datetime import datetime

HOST = "https://daily-cloudcode-pa.googleapis.com/v1internal:"
TIMEOUT = 10
SOURCE = "Antigravity Cloud Code quota (agy login)"
CLI_SOURCE = "Antigravity CLI (`agy usage`)"
CLI_TIMEOUT = 40
CLI_EVERY_S = 300  # at most one `agy usage` per process per 5 minutes, so a dead login never spawns on every refresh
LAST_CLI_RUN = None


def token_path():
    return os.path.join(os.path.expanduser("~"), ".gemini/antigravity-cli/antigravity-oauth-token")


def read_login_doc(path=None):
    """The agy token file as a dict, or None without a readable one."""
    try:
        with open(path or token_path()) as f:
            doc = json.load(f)
    except (OSError, ValueError):
        return None
    return doc if isinstance(doc, dict) else None


def email_of(doc):
    """The account's email as agy wrote it beside the token (`id_token_email`); None when absent."""
    email = (doc or {}).get("id_token_email")
    return email.strip() if isinstance(email, str) and "@" in email else None


def read_token(path=None, now=None, doc=None):
    """(access token, expired) or None when agy has no file login here. `doc` is an already-read token file."""
    if doc is None:
        doc = read_login_doc(path)
    token = (doc or {}).get("token")
    if not isinstance(token, dict):
        return None
    access, expiry = token.get("access_token"), token.get("expiry")
    if not isinstance(access, str) or not access.strip():
        return None
    try:
        # Go writes nanoseconds, more digits than fromisoformat takes.
        expires = datetime.fromisoformat(re.sub(r"\.\d+", "", expiry)).timestamp()
    except (TypeError, ValueError):
        expires = None
    return access.strip(), expires is not None and expires <= (time.time() if now is None else now)


class _NoRedirect(urllib.request.HTTPRedirectHandler):
    def redirect_request(self, req, fp, code, msg, headers, newurl):
        return None


def rpc(token, method):
    # loadCodeAssist answers the plan only for this metadata; the quota calls take an empty body.
    body = json.dumps({"metadata": {"ideType": "IDE_UNSPECIFIED", "platform": "PLATFORM_UNSPECIFIED",
                                    "pluginType": "GEMINI"}}).encode() if method == "loadCodeAssist" else b"{}"
    request = urllib.request.Request(
        HOST + method, data=body, method="POST",
        headers={"Authorization": f"Bearer {token}", "Content-Type": "application/json",
                 "User-Agent": "antigravity/cli"},
    )
    with urllib.request.build_opener(_NoRedirect()).open(request, timeout=TIMEOUT) as response:
        return json.loads(response.read() or b"{}")


def run(argv, cwd):
    """Run the CLI's own usage command and return its stdout. None when `agy` is not on PATH."""
    binary = shutil.which(argv[0])
    if not binary:
        return None
    try:
        # cwd is an empty private directory: agy treats its working directory as a workspace.
        done = subprocess.run([binary, *argv[1:]], cwd=cwd, capture_output=True, text=True, timeout=CLI_TIMEOUT,
                              stdin=subprocess.DEVNULL, check=False)
    except (OSError, subprocess.TimeoutExpired) as error:
        raise OSError(type(error).__name__) from None
    if done.returncode != 0:
        raise RuntimeError("the CLI exited with an error")
    return done.stdout


def cli_allowed(now):
    """True at most once per CLI_EVERY_S per process (a dead login must not spawn on every dashboard refresh)."""
    global LAST_CLI_RUN
    if LAST_CLI_RUN is not None and now - LAST_CLI_RUN < CLI_EVERY_S:
        return False
    LAST_CLI_RUN = now
    return True


def reset_cli_gate():
    global LAST_CLI_RUN
    LAST_CLI_RUN = None


def parse_usage(reply):
    """`agy usage --json` -> the card's windows, in the CLI's order. A bucket without both a readable
    remaining fraction and a known window is left out rather than shown as zero."""
    data = ((reply or {}).get("command") or {}).get("data") or {}
    windows = []
    for group in data.get("groups") or []:
        for bucket in group.get("buckets") or []:
            used = _used(bucket.get("remaining_fraction"))
            window = {"5h": "5-hour", "weekly": "weekly"}.get(bucket.get("window"))
            if used is None or not window:
                continue
            windows.append({"label": f"{group.get('name') or 'Models'} · {window}", "used": used, "limit": 100,
                            "unit": "%", "resets_at": bucket.get("reset_time")})
    return windows


def cli_quota(now=None, run=run, secret=""):
    """The card quota from the CLI's own `agy usage`: windows, or {"error": ...} when agy is not installed, the
    CLI failed, or it reported nothing readable. The CLI renews the token itself; nothing here holds the grant.
    `secret` (the lapsed access token) is cut out of anything shown."""
    at = time.time() if now is None else now

    def failed(error):
        # Scrub the lapsed token first, then shorten: cutting first could leave a half of it behind.
        error = (error.replace(secret, "<token>") if secret else error)[:160]
        return {"source": CLI_SOURCE, "at": at, "windows": [], "error": f"agy usage: {error}"}

    with tempfile.TemporaryDirectory(prefix="agy-usage-") as cwd:
        try:
            out = run(["agy", "usage", "--json"], cwd)
        except (OSError, RuntimeError) as error:
            # Only the kind: an OSError's own text can hold a path, a proxy URL or a credential.
            return failed(type(error).__name__)
    if out is None:
        return failed("agy not found on PATH")
    try:
        reply = json.loads(out)
    except ValueError:
        reply = {}
    windows = parse_usage(reply) if isinstance(reply, dict) and reply.get("status") == "SUCCESS" else []
    if not windows:
        # The CLI's own sentence for the failure (signed out, offline); scrubbed of the token like everything shown.
        return failed(str((reply.get("error_message") if isinstance(reply, dict) else None) or "no quota reported"))
    return {"source": CLI_SOURCE, "at": at, "windows": windows,
            "note": "one quota per agy login, shared by every client of it; read by the CLI's own `agy usage`"}


def _used(fraction):
    if isinstance(fraction, bool) or not isinstance(fraction, (int, float)) or not 0 <= fraction <= 1:
        return None
    return round((1 - fraction) * 100, 1)


def parse(summary, per_model=None, now=None):
    """The two replies -> a card quota of percentage windows. A bucket without a readable
    remaining fraction is left out rather than shown as zero."""
    windows = []
    groups = (summary or {}).get("groups") or []

    def gemini(group):
        return "gemini" in (group.get("displayName") or "").lower()

    for group in groups:
        name = group.get("displayName") or "Models"
        for bucket in group.get("buckets") or []:
            used = _used(bucket.get("remainingFraction", (bucket.get("remaining") or {}).get("remainingFraction")))
            if used is None:
                continue
            window = {"5h": "5-hour", "weekly": "weekly"}.get(bucket.get("window"), bucket.get("displayName") or "limit")
            windows.append({"label": f"{name} · {window}", "used": used, "limit": 100, "unit": "%",
                            "resets_at": bucket.get("resetTime")})
    weekly_gemini = any(gemini(g) and any(b.get("window") == "weekly" for b in g.get("buckets") or []) for g in groups)
    if not any(gemini(g) for g in groups):
        gemini_models = [b for b in (per_model or {}).get("buckets") or []
                         if str(b.get("modelId", "")).startswith("gemini-") and b.get("resetTime")
                         and _used(b.get("remainingFraction")) is not None]
        if gemini_models:
            tightest = min(gemini_models, key=lambda b: b["remainingFraction"])
            # The per-model reply carries only each model's five-hour bucket (measured 2026-12-20), so it stands
            # for that window alone; the weekly Gemini limit exists only in a summary group.
            windows.append({"label": "Gemini models · 5-hour", "used": _used(tightest["remainingFraction"]), "limit": 100,
                            "unit": "%", "resets_at": tightest["resetTime"]})
    note = "one quota per agy login, shared by every client of it"
    if not weekly_gemini:
        # Not a gap in this reader: no RPC that takes the CLI's token reports that window on a free account
        # (measured 2026-12-20); only the CLI's own `agy usage` shows it.
        note += "; Gemini weekly limit unknown here (only `agy usage` reports it on a free account)"
    elif not any(gemini(g) for g in groups):
        note += "; Gemini is the tightest per-model five-hour bucket"
    return {"source": SOURCE, "at": time.time() if now is None else now, "windows": windows, "note": note}


def plan_of(tier):
    """A loadCodeAssist reply -> the subscription. `currentTier` is the plan; `paidTier` only names the tier
    Google would sell this account next, so it is shown as the upgrade, never as the plan."""
    current, paid = (tier or {}).get("currentTier") or {}, (tier or {}).get("paidTier") or {}
    plan, name = _text(current, "id"), _text(current, "name")
    next_up = _text(paid, "name") if _text(paid, "id") != plan else None
    workspace = (tier or {}).get("isWorkspaceUser")
    return {"plan": plan, "plan_name": name, "upgrade_to": next_up,
            "workspace": workspace if isinstance(workspace, bool) else None}


def _text(node, key):
    value = node.get(key) if isinstance(node, dict) else None
    return value if isinstance(value, str) and value.strip() else None


def read_plan(account, token, call):
    """Add the plan to `account` from loadCodeAssist. The plan is optional: losing it must not cost the quota,
    and only a failure's kind is kept, never its text."""
    try:
        tier = call(token, "loadCodeAssist")
        if isinstance(tier, dict):
            account.update(plan_of(tier))
    except urllib.error.HTTPError as error:
        account["error"] = f"loadCodeAssist HTTP {error.code}"
    except Exception as error:  # noqa: BLE001 - vendor failures are isolated and credentials never enter error text
        account["error"] = f"loadCodeAssist: {type(error).__name__}"


def agy_quota(now=None, login=None, call=rpc, login_doc=None, run=run):
    """Card quota for the signed-in agy. None without an agy login (unknown, not zero);
    {"error": ...} when the token expired or Cloud Code refused or could not be reached.
    `account` (email from the token file, plan from loadCodeAssist) is added whenever a login exists.
    A lapsed token is renewed only by the CLI's own `agy usage` (see the module doc), never here."""
    doc = login_doc if login_doc is not None else (None if login is not None else read_login_doc())
    if login is None:
        login = read_token(now=now, doc=doc)
    account = {"email": email_of(doc), "plan": None, "plan_name": None, "upgrade_to": None, "workspace": None}
    if not login:
        return None
    token, expired = login
    now = time.time() if now is None else now
    if expired:
        cli = None
        if run is not None:
            if cli_allowed(now):
                cli = cli_quota(now, run, token)
            else:
                cli = {"error": f"agy usage not run again: at most once per {CLI_EVERY_S // 60} minutes"}
        if not (cli and cli.get("windows")):
            why = f" ({cli['error']})" if cli else ""
            return {"error": f"agy access token expired; the `agy` CLI renews it on its next use{why}", "account": account}
        # The CLI renewed the token and has no plan of its own, so the plan is read with what it just wrote.
        renewed = read_token(now=now) if login_doc is None else None
        if renewed and not renewed[1]:
            read_plan(account, renewed[0], call)
        cli["account"] = account
        return cli
    method = "retrieveUserQuotaSummary"
    try:
        summary = call(token, method)
        method = "retrieveUserQuota"
        try:
            per_model = call(token, method)
        except Exception:  # noqa: BLE001 - the per-model reply only fills a group the summary lacks
            per_model = None
        if not isinstance(summary, dict):
            raise TypeError("invalid summary")
        parsed = parse(summary, per_model if isinstance(per_model, dict) else None, now)
    except urllib.error.HTTPError as error:
        return {"error": f"{method} HTTP {error.code}", "account": account}
    except Exception as error:  # noqa: BLE001 - vendor failures are isolated and credentials never enter error text
        return {"error": f"{method}: {type(error).__name__}", "account": account}
    read_plan(account, token, call)
    parsed["account"] = account
    return parsed


if __name__ == "__main__":
    print(json.dumps(agy_quota(), indent=2))
