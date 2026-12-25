"""Antigravity (`agy`) account: model quota and the plan behind a login.

The quota comes from the CLI's own `agy usage --json` (agy 1.5.22+) whenever `agy` can be found: it is the only
source that carries every bucket, each with the window the CLI names, including the weekly Gemini limit. Where
there is no CLI, the same numbers are read over HTTPS from Cloud Code's `retrieveUserQuotaSummary` with the
access token agy stores; on a free account that reply has no Gemini group at all, and the per-model reply
(`retrieveUserQuota`) is not turned into meters because which window its rows describe depends on the account
(five hours on a free account, about a week on a Starter one), so no label for it can be true. The plan comes
from `loadCodeAssist` (`currentTier`), and the account's email sits beside the token as `id_token_email`.

agy writes its session to `~/.gemini/antigravity-cli/antigravity-oauth-token` (its file store, used when no
keyring is reachable). The router's `agy-api` backend can be pointed at another session file
(`CCP_AGY_API_TOKEN_FILE`, or `agyApi.tokenFile` in the router's config), so the `agy` card and the `agy-api`
card each read the file their own backend uses, and show the same account only when it is the same file.

This file never refreshes or writes a token: the CLI owns the refresh. agy's access tokens last an hour, so a
machine where nothing else runs agy is lapsed most of the time; `agy usage` renews the token under the CLI's own
lock, at most once per CLI_EVERY_S per process. Read-only; costs no inference.
"""

import json
import os
import re
import shutil
import subprocess
import sys
import tempfile
import threading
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
CLI_WAIT_S = CLI_TIMEOUT + 5  # how long a reader with a lapsed token waits for another reader's `agy usage`
CLI_MAX_BYTES = 1 << 20
# The tiers loadCodeAssist is known to name. Anything else is shown on the card but never becomes a metric label.
TIERS = ("free-tier", "standard-tier", "g1-plus-tier", "g1-pro-tier", "g1-ultra-tier")
WINDOWS = {"5h": "5-hour", "weekly": "weekly"}
EMAIL = re.compile(r"^[^@\s]+@[^@\s]+\.[^@\s]+$")
_gate = threading.Lock()
_cli_running = threading.Event()  # clear while an `agy usage` this process started is in flight
_cli_running.set()
_last_cli_run = None  # monotonic seconds of the last `agy usage` this process started


# ---- the login -------------------------------------------------------------------------------

def token_path():
    """The session file the `agy` CLI writes."""
    return os.path.join(os.path.expanduser("~"), ".gemini/antigravity-cli/antigravity-oauth-token")


def enabled():
    """The router's own switch (config.rs `agy_api_enabled`): off unless set, so a card never uses the login either."""
    if "CCP_AGY_API_ENABLED" in os.environ:
        return os.environ["CCP_AGY_API_ENABLED"].strip().lower() in ("1", "true", "yes", "on")
    return _router_node("agyApi").get("enabled") is True


def _router_node(section):
    """One section of the Rust router's config.json, {} when absent. `CCP_CONFIG_DIR` names the config dir, else
    XDG's (not on macOS, where the router always uses ~/.config)."""
    if os.environ.get("CCP_CONFIG_DIR"):
        config_dir = os.environ["CCP_CONFIG_DIR"]
    elif sys.platform == "darwin":
        config_dir = os.path.expanduser("~/.config/claude-code-proxy")
    else:
        config_dir = os.path.join(os.environ.get("XDG_CONFIG_HOME") or os.path.expanduser("~/.config"), "claude-code-proxy")
    try:
        with open(os.path.join(config_dir, "config.json")) as f:
            node = json.load(f).get(section)
        return node if isinstance(node, dict) else {}
    except (OSError, ValueError, AttributeError):
        return {}


def _router_setting(env_name, section, key):
    """A text setting the router reads: the environment first, else `section.key` in its config.json. As in config.rs
    `agy_api_setting`, the value is trimmed and a blank one falls through. None when neither names it."""
    def blank(value):
        return value.strip() if isinstance(value, str) and value.strip() else None
    return blank(os.environ.get(env_name)) or blank(_router_node(section).get(key))


def api_token_path():
    """The session file the router's `agy-api` backend uses: its own setting, else the CLI's (config.rs
    `agy_api_token_file`)."""
    return _router_setting("CCP_AGY_API_TOKEN_FILE", "agyApi", "tokenFile") or token_path()


def read_login_doc(path, tries=3):
    """A session file as (access token, expiry, email), each None when absent or unreadable. Only these three
    fields are kept: the refresh grant in the same file is never held by this module.
    agy rewrites the file in place when it renews, so a read can land on a half-written file: it is tried again
    for a moment before being called unreadable."""
    for attempt in range(tries):
        try:
            with open(path) as f:
                doc = json.load(f)
            break
        except (OSError, ValueError):
            if attempt + 1 < tries:
                time.sleep(0.05)
    else:
        return None, None, None
    token = doc.get("token") if isinstance(doc, dict) else None
    access = token.get("access_token") if isinstance(token, dict) else None
    expiry = token.get("expiry") if isinstance(token, dict) else None
    email = doc.get("id_token_email") if isinstance(doc, dict) else None
    return (_plain(access), expiry if isinstance(expiry, str) and expiry else None,
            email.strip() if isinstance(email, str) and EMAIL.match(email.strip()) else None)


def _plain(value):
    return value.strip() if isinstance(value, str) and value.strip() else None


def _expired(access, expiry, now=None):
    """(access token, expired) for one read of a session file: (None, None) without an access token.
    With no readable expiry the token is treated as lapsed: an RPC with it would 401 and nothing would renew it."""
    if not access:
        return None, None
    try:
        # agy writes RFC 3339 with nanoseconds and a zone; the fractional part is more than fromisoformat takes.
        expires = datetime.fromisoformat(re.sub(r"\.\d+", "", expiry or "")).timestamp()
    except (TypeError, ValueError):
        return access, True
    return access, expires <= (time.time() if now is None else now)


def read_token(path=None, now=None):
    """(access token, expired) or None when agy has no readable session at `path`."""
    token, expired = _expired(*read_login_doc(path or token_path())[:2], now)
    return (token, expired) if token else None


# ---- reading the vendor ----------------------------------------------------------------------

class _NoRedirect(urllib.request.HTTPRedirectHandler):
    def redirect_request(self, req, fp, code, msg, headers, newurl):
        return None


def rpc(token, method):
    """One Cloud Code RPC. loadCodeAssist answers the plan only for its metadata; the quota call takes no body."""
    body = json.dumps({"metadata": {"ideType": "IDE_UNSPECIFIED", "platform": "PLATFORM_UNSPECIFIED",
                                    "pluginType": "GEMINI"}}).encode() if method == "loadCodeAssist" else b"{}"
    request = urllib.request.Request(
        HOST + method, data=body, method="POST",
        headers={"Authorization": f"Bearer {token}", "Content-Type": "application/json",
                 "User-Agent": "antigravity/cli"},
    )
    with urllib.request.build_opener(_NoRedirect()).open(request, timeout=TIMEOUT) as response:
        return json.loads(response.read() or b"{}")


def agy_binary():
    """Where `agy` is: CCP_AGY_BINARY, then `agy.binary` in the router's config, then PATH, then the installer's
    `~/.local/bin/agy` (the router's own order, config.rs `agy_binary` and agy::agy_binary). None when nowhere.
    A configured name that is not an absolute path is looked up on PATH: it is never resolved against the
    private directory the CLI runs in."""
    configured = _router_setting("CCP_AGY_BINARY", "agy", "binary") or "agy"
    if os.path.isabs(configured):
        return configured if os.access(configured, os.X_OK) else None
    name = os.path.basename(configured)
    return shutil.which(name) or next((p for p in (os.path.expanduser(f"~/.local/bin/{name}"),) if os.access(p, os.X_OK)), None)


def run(argv, cwd, binary=None, env=None):
    """Run `agy usage --json` and return (its stdout, whether the CLI calls it a success). None when no `agy`
    is installed. The child gets a clean environment: the proxy variables that route Claude traffic through the
    account proxy would otherwise decide how the CLI reaches Google, and no other secret of this process is
    its business."""
    binary = agy_binary() if binary is None else binary
    if not binary:
        return None
    child_env = {"HOME": os.environ.get("HOME", ""), "PATH": os.defpath, "LANG": os.environ.get("LANG", "C.UTF-8"),
                 "TMPDIR": os.environ.get("TMPDIR", "/tmp"), "SYSTEM": os.environ.get("SYSTEM", "")}
    child_env.update({k: v for k, v in (env or os.environ).items()
                      if k in ("CCP_CONFIG_DIR", "XDG_CONFIG_HOME", "XDG_DATA_HOME", "XDG_CACHE_HOME", "GEMINI_DIR")})
    try:
        # cwd is an empty private directory: agy treats its working directory as a workspace.
        done = subprocess.run([binary, *argv[1:]], cwd=cwd, env=child_env, capture_output=True, text=True,
                              errors="replace", timeout=CLI_TIMEOUT, stdin=subprocess.DEVNULL, check=False)
    except (OSError, subprocess.TimeoutExpired, ValueError) as error:
        raise OSError(type(error).__name__) from None
    return done.stdout[:CLI_MAX_BYTES], done.returncode == 0


def cli_allowed(now=None):
    """True when this caller may run `agy usage` now: at most once per CLI_EVERY_S per process, under threads and
    clock changes alike (a dead login must not spawn on every dashboard refresh). The caller that wins must report
    the run with `cli_finished()`. The gate keeps its OWN monotonic clock: a caller's `now` (a wall-clock time
    from a test, or a card's reading time) never reaches it, so two readers of one moment always agree."""
    global _last_cli_run
    with _gate:
        at = time.monotonic() if now is None else now
        if _last_cli_run is not None and 0 <= at - _last_cli_run < CLI_EVERY_S:
            return False
        _last_cli_run = at
        _cli_running.clear()  # a run is in flight until this caller reports cli_finished()
        return True


def cli_finished():
    """The run `cli_allowed` let through is over: whoever is waiting for its renewal may read the file now."""
    _cli_running.set()


def cli_waited_out():
    """Wait, bounded, for an `agy usage` another reader started, so a lapsed token is read again only after the
    CLI had its chance to renew it. Returns once no run is in flight, or after CLI_WAIT_S."""
    _cli_running.wait(CLI_WAIT_S)


def reset_cli_gate():
    global _last_cli_run
    with _gate:
        _last_cli_run = None
        _cli_running.set()


def _bucket(node, fraction_key, reset_key):
    """(fraction left, reset time) for one quota bucket, or None when it is not a readable window.
    Google leaves the fraction out when it is 0 (a proto3 default), so a bucket with a window and a reset time
    but no fraction is one with NOTHING left: it is shown as spent, never dropped. A bucket with neither is not
    known to be a live window, so it is left out rather than drawn as a full bar."""
    window = node.get("window") if isinstance(node, dict) else None
    if not isinstance(window, str) or window not in WINDOWS:  # a list or dict here must never raise
        return None
    fraction, reset = node.get(fraction_key), node.get(reset_key)
    if fraction is None and reset:
        fraction = 0
    if isinstance(fraction, bool) or not isinstance(fraction, (int, float)) or not 0 <= fraction <= 1:
        return None
    return fraction, reset if isinstance(reset, str) and reset else None


NAME = re.compile(r"^[A-Za-z0-9][A-Za-z0-9 .+&()'-]{0,47}$")


def _name(value):
    """A vendor's group name, only when it is a plain short name. It is the one vendor string the card shows as a
    label: markup, a path, an address or a credential in its place becomes the neutral "Models" (the card escapes
    whatever it shows regardless)."""
    return value if isinstance(value, str) and NAME.match(value) else "Models"


def _meters(groups, name_key, fraction_key, reset_key):
    """`groups[]{name, buckets[]{window, fraction, reset}}` -> the card's windows, in the vendor's order. Both
    of Google's shapes are this one, camelCase over RPC and snake_case from the CLI. Malformed groups and buckets
    are skipped: vendor data never raises into the dashboard.
    A label that appears twice is kept once, and the MORE USED of the two wins: a spent bucket is never hidden by
    a full one that shares its name (two groups whose names both fall back to "Models", or one name sent twice)."""
    windows, index = [], {}
    for group in groups if isinstance(groups, list) else []:
        buckets = group.get("buckets") if isinstance(group, dict) else None
        for bucket in buckets if isinstance(buckets, list) else []:
            read = _bucket(bucket, fraction_key, reset_key)
            if read is None:
                continue
            left, reset = read
            label = f'{_name(group.get(name_key))} · {WINDOWS[bucket["window"]]}'
            window = {"label": label, "used": round((1 - left) * 100, 1), "limit": 100, "unit": "%", "resets_at": reset}
            if label in index:
                if window["used"] > windows[index[label]]["used"]:
                    windows[index[label]] = window
                continue
            index[label] = len(windows)
            windows.append(window)
    return windows


def parse_usage(reply):
    """`agy usage --json` -> the card's windows, each with the window the CLI names."""
    command = reply.get("command") if isinstance(reply, dict) else None
    data = command.get("data") if isinstance(command, dict) else None
    return _meters(data.get("groups") if isinstance(data, dict) else None, "name", "remaining_fraction", "reset_time")


def parse(summary, per_model=None, now=None):
    """The RPC summary -> a card quota of percentage windows, from the summary's own groups only.
    `per_model` is accepted and ignored: see the module doc for why it makes no meters."""
    groups = summary.get("groups") if isinstance(summary, dict) else None
    windows = _meters(groups, "displayName", "remainingFraction", "resetTime")
    note = "one quota per agy login, shared by every client of it"
    if not any(w["label"].lower().startswith("gemini") and w["label"].endswith("weekly") for w in windows):
        # This reply carries no weekly Gemini limit (so on a free account, measured 2026-12-20); only the CLI's
        # own `agy usage` does, so the card does not pretend the reading is complete.
        note += "; Gemini weekly limit not in this reply (the CLI's `agy usage` reports it)"
    return {"source": SOURCE, "at": time.time() if now is None else now, "windows": windows, "note": note}


def plan_of(tier):
    """A loadCodeAssist reply -> the subscription. `plan` is the tier the account is on (`currentTier`).
    `paid_tier` is only what the reply puts in `paidTier`, named as such: on a free account it reads like the plan
    Google offers (Pro, while its own upgrade text names Ultra), and it is not known what it means on a paid one,
    so it is neither "the plan" nor a promised next tier."""
    if not isinstance(tier, dict):
        return {"plan": None, "plan_name": None, "paid_tier": None, "workspace": None}
    current, paid = tier.get("currentTier"), tier.get("paidTier")
    current = current if isinstance(current, dict) else {}
    paid = paid if isinstance(paid, dict) else {}
    workspace = tier.get("isWorkspaceUser")
    return {"plan": _text(current, "id"), "plan_name": _text(current, "name"), "paid_tier": _text(paid, "id"),
            "workspace": workspace if isinstance(workspace, bool) else None}


def _text(node, key):
    value = node.get(key) if isinstance(node, dict) else None
    return value if isinstance(value, str) and value.strip() else None


def cli_quota(now=None, run=run, binary=None):
    """The card quota from the CLI's own `agy usage`: windows, or {"error": ...} when agy is not installed, the
    CLI failed, or it reported nothing readable. The CLI renews the token itself; nothing here holds the grant.
    Diagnostics are this module's own fixed sentences: the CLI's text (a path, a proxy URL, an account) is
    classified, never forwarded."""
    at = time.time() if now is None else now

    def failed(error, signed_out=False):
        return {"source": CLI_SOURCE, "at": at, "windows": [], "error": f"agy usage: {error}", "signed_out": signed_out}

    with tempfile.TemporaryDirectory(prefix="agy-usage-") as cwd:
        try:
            out = run(["agy", "usage", "--json"], cwd, binary)
        except (OSError, RuntimeError, ValueError) as error:
            return failed(type(error).__name__)
    if out is None:
        return failed("agy not found")
    text, ok = out
    try:
        reply = json.loads(text)
    except ValueError:
        return failed("no readable reply" if ok else "the CLI exited with an error")
    if not isinstance(reply, dict):
        return failed("unrecognised reply")
    windows = parse_usage(reply)
    if ok and reply.get("status") == "SUCCESS" and windows:
        return {"source": CLI_SOURCE, "at": at, "windows": windows,
                "note": "one quota per agy login, shared by every client of it; read by the CLI's own `agy usage`"}
    message = str(reply.get("error_message") or reply.get("status") or "").lower()
    if "not signed in" in message or "sign in" in message or "unauthenticated" in message or "login" in message:
        return failed("not signed in, says the CLI", signed_out=True)
    if not ok:
        return failed("the CLI exited with an error")
    return failed("no quota reported")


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


def rpc_quota(account, token, call, now):
    """The quota from the RPC summary. None when that call failed; the reason goes into `account`."""
    try:
        summary = call(token, "retrieveUserQuotaSummary")
        if not isinstance(summary, dict):
            raise TypeError("invalid summary")
    except urllib.error.HTTPError as error:
        account["error"] = f"retrieveUserQuotaSummary HTTP {error.code}"
        return None
    except Exception as error:  # noqa: BLE001 - vendor failures are isolated and credentials never enter error text
        account["error"] = f"retrieveUserQuotaSummary: {type(error).__name__}"
        return None
    return parse(summary, None, now)


def same_file(a, b):
    """Whether two paths name the same file (symlinks and `..` resolved); False when either is missing."""
    try:
        return a is not None and b is not None and os.path.realpath(a) == os.path.realpath(b)
    except (OSError, TypeError, ValueError):
        return False


def agy_quota(now=None, login=None, call=rpc, login_doc=None, run=run, path=None):
    """Card quota for one agy session file (`path`, the CLI's by default). None without a readable session
    (unknown, not zero); {"error": ...} when the quota could not be read on any path.
    `account` is added whenever a session file is readable: `email` from that file, `plan` from loadCodeAssist,
    and `signed_in` False only when something positively said so (the CLI's own "not signed in", or a 401 from
    Google for a token that was NOT known to be lapsed); a lapsed token proves nothing, so it stays None.
    `login` (a test's `(access token, expired)` with the email in `login_doc`) and `run` are for tests.

    `agy usage` reads and renews only the CLI's OWN session file, whatever file this card is for. So the CLI is
    run only when `path` is that file: a card for another session (`agy-api` can be pointed at one) goes straight
    to the RPCs with its own token, and never shows the CLI's account under another name."""
    if not enabled():
        return None
    uses_cli = login is not None  # a test's login stands for the CLI's own
    if login is not None:
        token, expired, email = login[0], login[1], (login_doc or {}).get("id_token_email")
    else:
        path = path or token_path()
        uses_cli = same_file(path, token_path())
        # The token and whose it is come from ONE read of the file, so a card never pairs one account's email
        # with another's plan (a sign-in that changes between two reads).
        access, expiry, email = read_login_doc(path)
        token, expired = _expired(access, expiry, now)
        if not token:
            return None
    now = time.time() if now is None else now
    account = {"email": email, "plan": None, "plan_name": None, "paid_tier": None, "workspace": None, "signed_in": None}

    def signed_out(reason):
        account["signed_in"] = False
        return {"error": reason, "account": account}

    def reread():
        """The file again, after a CLI run: token, expiry and email from ONE read, so the plan is never read with
        one account's token under another's email. Nothing changes while the new read is still lapsed."""
        nonlocal token, expired
        access, expiry, email = read_login_doc(path)
        fresh = _expired(access, expiry, now)
        if fresh[0] and not fresh[1]:
            token, expired = fresh
            account["email"] = email

    # The CLI first: it has every bucket, and it renews the token itself. When the gate holds it back, or no
    # `agy` is installed, the RPCs still answer with the token in the file.
    cli, held = None, None
    if run is not None and uses_cli:
        if cli_allowed():  # the gate's own clock: `now` is a wall-clock reading and must not reach it
            try:
                cli = cli_quota(now, run)
            finally:
                cli_finished()  # whatever happened, a reader waiting on this run is let go
        else:
            held = f"agy usage not run again: at most once per {CLI_EVERY_S // 60} minutes"
            if expired and path:
                # The reader the gate let through may be renewing the token right now (a lapsed token's RPCs
                # would 401). Waiting returns at once when nothing is in flight; when something is, the file is
                # read again only after the CLI had its chance to rewrite it.
                cli_waited_out()
                reread()
    if cli and cli.get("windows"):
        if path:
            reread()  # the CLI just rewrote the file: the plan is read with what it wrote
        read_plan(account, token, call)
        cli["account"] = account
        return cli
    if cli and cli.get("signed_out"):
        return signed_out(cli["error"])
    cli_note = (cli and cli.get("error")) or held
    quota_error, result = None, None
    if not expired:
        result = rpc_quota(account, token, call, now)
        quota_error = account.pop("error", None)  # remembered for the 401 check; a failure is not the plan's
    if result is not None:
        read_plan(account, token, call)  # a failed plan read leaves its own reason on `account`
        if cli_note:
            result["note"] += f" ({cli_note})"
        result["account"] = account
        return result
    # Still no quota. A token known to be lapsed is sent nowhere: Google would answer 401 to it, and that must
    # never be read as "signed out" for a session that only needs renewing.
    if expired:
        reasons = [r for r in (cli_note, "the access token has lapsed") if r]
        return {"error": "agy quota unknown" + (f" ({'; '.join(reasons)})" if reasons else ""), "account": account}
    read_plan(account, token, call)
    if "HTTP 401" in (quota_error or "") or account.get("error") == "loadCodeAssist HTTP 401":
        return signed_out("Google refused this session (401); run `agy login`")
    reasons = [r for r in (cli_note, quota_error, account.get("error")) if r]
    return {"error": "agy quota unknown" + (f" ({'; '.join(reasons)})" if reasons else ""), "account": account}


if __name__ == "__main__":
    print(json.dumps(agy_quota(), indent=2))
