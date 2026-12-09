"""Read Moonshot monetary credit with the router's Moonshot API key, else its Kimi auth store, and
the Kimi Coding plan windows (`api.kimi.com/coding/v1/usages`) with the Kimi login.

The caller supplies the router's current endpoint from its model catalogue metadata.
Never refresh, write auth, or infer token limits.
"""

import json
import math
import os
import time
import urllib.error
import urllib.request
from pathlib import Path

BALANCE_BASE = "https://api.moonshot.ai/v1"
# shortcut: the global Coding host only; a kimi.ai account (CCP_KIMI_OAUTH_HOST) would need its own host here.
CODING_USAGES = "https://api.kimi.com/coding/v1/usages"
CODING_LABELS = {"limit_5h": "5h", "limit_month_total": "Monthly", "limit_month_code": "Monthly code"}
TIMEOUT = 10


def _root():
    return Path(os.environ.get("CCP_CONFIG_DIR") or
                Path(os.environ.get("XDG_CONFIG_HOME") or Path.home() / ".config") / "claude-code-proxy")


def read_login():
    try:
        key = (_root() / "kimi/api_key").read_text().strip()
    except OSError:
        key = ""
    return key or read_coding_login()


def read_coding_login():
    root = _root()
    paths = [root / "kimi/auth.json", Path.home() / ".config/claude-code-proxy/kimi/auth.json"]
    for path in dict.fromkeys(paths):
        try:
            token = json.loads(path.read_text()).get("access")
        except (OSError, ValueError, AttributeError):
            continue
        if isinstance(token, str) and token.strip():
            return token.strip()
    return None


class _NoRedirect(urllib.request.HTTPRedirectHandler):
    def redirect_request(self, req, fp, code, msg, headers, newurl):
        return None


def fetch(token, endpoint):
    request = urllib.request.Request(endpoint, headers={"Authorization": f"Bearer {token}",
                                                     "Accept": "application/json"})
    with urllib.request.build_opener(_NoRedirect()).open(request, timeout=TIMEOUT) as response:
        return json.load(response)


def _valid(value):
    return isinstance(value, (int, float)) and not isinstance(value, bool) and math.isfinite(value)


def coding_windows(reply):
    windows = []
    for key, window in (reply.get("usages") or {}).items():
        ratio = window.get("used_ratio") if isinstance(window, dict) else None
        if _valid(ratio):
            windows.append({"label": CODING_LABELS.get(key, key), "used": ratio * 100, "limit": 100, "unit": "%",
                            "resets_at": window.get("reset_time")})
    return windows


def kimi_quota(base_url=None, now=None, login=None, call=fetch, coding_login=None):
    snapshot = _balance(base_url, now, login, call)
    token = read_coding_login() if coding_login is None else coding_login
    if not token:
        return snapshot
    try:
        reply = call(token, CODING_USAGES)
        windows = coding_windows(reply) if isinstance(reply, dict) else []
    except Exception:  # noqa: BLE001 - an expired login or vendor failure leaves the plan unknown, never zero
        windows = []
    if not windows:
        snapshot["note"] += "; Coding plan usage unreadable (Kimi login expired, refused or unreachable)"
    else:
        credit = snapshot["state"] == "available"
        snapshot.pop("error", None)
        snapshot.update(windows=windows, source="Kimi Coding usages API (Kimi login)" + (" and " + snapshot["source"] if credit else ""),
                        note="Coding plan windows" + ("; credit is money, not a token allowance" if credit else ""))
    return snapshot


def _balance(base_url, now, login, call):
    snapshot = {"source": "Moonshot balance API", "at": time.time() if now is None else now,
                "state": "unavailable", "windows": [],
                "note": "Balance unavailable; token quota is not reported"}
    if not isinstance(base_url, str) or base_url.rstrip("/") != BALANCE_BASE:
        snapshot["note"] = "No Moonshot credit for this Kimi endpoint; Coding plan usage needs a readable Kimi login"
        return snapshot
    token = read_login() if login is None else login
    if not token:
        snapshot["note"] = "No readable Kimi access credential on the dashboard host"
        return snapshot
    try:
        reply = call(token, BALANCE_BASE + "/users/me/balance")
        if not isinstance(reply, dict) or reply.get("code") != 0 or reply.get("status") is not True:
            return snapshot
        data = reply.get("data")
        if not isinstance(data, dict):
            return snapshot
        balances = {name: data.get(name + "_balance") for name in ("available", "voucher", "cash")}
        if not _valid(balances["available"]):
            return snapshot
        snapshot.update(state="available", currency="credits",
                        balances={name: value for name, value in balances.items() if _valid(value)},
                        note="Monetary credit, not a token allowance or percentage quota")
    except urllib.error.HTTPError as error:
        snapshot.update(state="error", error=f"Kimi balance HTTP {error.code}")
    except Exception:  # noqa: BLE001 - no vendor text or credentials in optional dashboard data
        snapshot.update(state="error", error="Kimi balance request failed")
    return snapshot
