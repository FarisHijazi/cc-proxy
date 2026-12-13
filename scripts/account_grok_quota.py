"""Grok Build plan usage, read the way `grok usage` reads it.

Measured with grok 2.0.15 behind mitmproxy (2026-12-11): `grok usage --json` signs in to Cursor's
backend with the CLI's own login (`$GROK_HOME/auth.json`, `cursor::session.key`, issued by
authentication.cursor.sh) and calls the same api2.cursor.sh DashboardService GetCurrentPeriodUsage /
GetPlanInfo / GetHardLimit RPCs as cursor-agent's `/usage`. Its "Monthly limit N%" is
`planUsage.totalPercentUsed` and "Next reset" is `billingCycleEnd`. So this reads that login fresh
(never written or refreshed: the CLI owns refresh) and reuses account_cursor_quota. Read-only; costs
no inference. The plan is a Cursor account's: every client of that account draws on it.

The proxy's own `grok` backend signs in separately (auth.x.ai, `claude-codex grok login`); no usage
endpoint has been measured for that login, so it is not read here.
"""

import json
import os
import runpy
import time
from datetime import UTC, datetime
from pathlib import Path

_cursor = runpy.run_path(str(Path(__file__).with_name("account_cursor_quota.py")), run_name="account_cursor_quota")
cursor_quota, connect_call = _cursor["cursor_quota"], _cursor["connect_call"]


def auth_path():
    return os.path.join(os.environ.get("GROK_HOME") or os.path.expanduser("~/.grok"), "auth.json")


def read_token(path=None):
    try:
        with open(path or auth_path()) as f:
            token = (json.load(f).get("cursor::session") or {}).get("key")
    except (OSError, ValueError, AttributeError):
        return None
    return (token.strip() or None) if isinstance(token, str) else None


def card(quota):
    """account_cursor_quota's snapshot as the grok card, in `grok usage`'s terms."""
    if not quota or quota.get("error"):
        return quota
    included, on_demand = quota.get("included"), quota.get("on_demand")
    resets = datetime.fromtimestamp(quota["resets_at"], UTC).isoformat() if quota.get("resets_at") else None
    windows = []
    if included and (included.get("limit_cents") or 0) > 0:
        windows.append({"label": "Monthly", "used": included["total_percent"], "limit": 100, "unit": "%",
                        "resets_at": resets})
    if on_demand and on_demand["enabled"]:
        limit = on_demand["limit_cents"]
        windows.append({"label": "Pay as you go", "used": on_demand["used_cents"] / 100,
                        "limit": limit / 100 if limit else None, "unit": "USD", "resets_at": resets})
    plan = f"{quota['plan']} plan, " if quota.get("plan") else ""
    return {"source": "cursor DashboardService (Grok Build CLI login)", "at": quota["at"], "windows": windows,
            "note": f"{plan}the Grok CLI's Cursor account: one budget shared by every client of that account"}


def grok_quota(now=None, token=None, call=connect_call):
    """None when there is no Grok CLI login (unknown, not zero); {"error": ...} on a vendor failure."""
    token = read_token() if token is None else token
    if not token:
        return None
    quota = cursor_quota(time.time() if now is None else now, token=token, call=call)
    if quota and quota.get("error"):
        return {"error": quota["error"].replace("GetCurrentPeriodUsage", "Grok usage", 1)}
    return card(quota)


if __name__ == "__main__":
    print(json.dumps(grok_quota(), indent=2))
