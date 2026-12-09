"""Coding-plan quota for the router's API-key vendors (Z.ai GLM, MiniMax), read with the same key.

Z.ai: `GET api.z.ai/api/monitor/usage/quota/limit` (the endpoint Z.ai's usage page reads).
MiniMax: `GET api.minimax.io/v1/token_plan/remains` (platform.minimax.io M Plan FAQ).
Both are read-only and cost no inference. Returns a dashboard card quota (`windows`), None when
there is no key (unknown, not zero), or {"error": ...} with no vendor text or key.
"""

import json
import math
import os
import time
import urllib.error
import urllib.request
from datetime import UTC, datetime
from pathlib import Path

# shortcut: global hosts only, as the router's default base URLs; read CCP_*_BASE_URL if a China host is ever used.
ZAI_ENDPOINT = "https://api.z.ai/api/monitor/usage/quota/limit"
MINIMAX_ENDPOINT = "https://api.minimax.io/v1/token_plan/remains"
TIMEOUT = 10
# Z.ai's `unit` codes, as observed on 2026-12-09 against `nextResetTime` (3 = hours, 5 = months).
ZAI_UNITS = {3: "h", 5: " month"}
ZAI_KINDS = {"TOKENS_LIMIT": "Tokens", "TIME_LIMIT": "MCP tools"}


def read_key(vendor):
    root = Path(os.environ.get("CCP_CONFIG_DIR") or
                Path(os.environ.get("XDG_CONFIG_HOME") or Path.home() / ".config") / "claude-code-proxy")
    try:
        return (root / vendor / "api_key").read_text().strip() or None
    except OSError:
        return None


class _NoRedirect(urllib.request.HTTPRedirectHandler):
    def redirect_request(self, req, fp, code, msg, headers, newurl):
        return None


def fetch(endpoint, key):
    request = urllib.request.Request(endpoint, headers={"Authorization": f"Bearer {key}", "Accept": "application/json"})
    with urllib.request.build_opener(_NoRedirect()).open(request, timeout=TIMEOUT) as response:
        return json.load(response)


def _number(value):
    return isinstance(value, (int, float)) and not isinstance(value, bool) and math.isfinite(value)


def _iso(ms):
    return datetime.fromtimestamp(ms / 1000, UTC).isoformat() if _number(ms) and ms > 0 else None


def _span(seconds):
    hours = seconds / 3600
    return "Weekly" if round(hours) == 168 else f"{hours:g}h" if hours < 48 else f"{hours / 24:g}d"


def zai_parse(reply, now=None):
    data = reply.get("data") if reply.get("success") is True else None
    if not isinstance(data, dict):
        raise ValueError("unsuccessful quota reply")
    windows = []
    for limit in data.get("limits") or []:
        if not isinstance(limit, dict):
            continue
        unit = ZAI_UNITS.get(limit.get("unit"))
        span = f" {limit.get('number')}{unit}" if unit and _number(limit.get("number")) else ""
        label = ZAI_KINDS.get(limit.get("type"), str(limit.get("type"))) + span
        resets = _iso(limit.get("nextResetTime"))
        if _number(limit.get("usage")) and limit["usage"] > 0 and _number(limit.get("currentValue")):
            windows.append({"label": label, "used": limit["currentValue"], "limit": limit["usage"],
                            "unit": "calls", "resets_at": resets})
        elif _number(limit.get("percentage")):
            windows.append({"label": label, "used": float(limit["percentage"]), "limit": 100, "unit": "%",
                            "resets_at": resets})
    level = data.get("level")
    return {"source": "Z.ai usage API (router's Z.ai key)", "at": time.time() if now is None else now,
            "windows": windows, "note": f"{level} plan" if isinstance(level, str) and level else ""}


def minimax_parse(reply, now=None):
    if (reply.get("base_resp") or {}).get("status_code") != 0:
        raise ValueError("unsuccessful remains reply")
    windows = []
    for model in reply.get("model_remains") or []:
        if not isinstance(model, dict):
            continue
        prefix = "" if model.get("model_name") == "general" else f"{model.get('model_name')} "
        for left, start, end in (("current_interval_remaining_percent", "start_time", "end_time"),
                                 ("current_weekly_remaining_percent", "weekly_start_time", "weekly_end_time")):
            if not _number(model.get(left)):
                continue
            span = _span((model[end] - model[start]) / 1000) if _number(model.get(start)) and _number(model.get(end)) else "Window"
            windows.append({"label": prefix + span, "used": 100 - float(model[left]), "limit": 100, "unit": "%",
                            "resets_at": _iso(model.get(end))})
    return {"source": "MiniMax token plan API (router's MiniMax key)", "at": time.time() if now is None else now,
            "windows": windows, "note": "percent left as MiniMax reports it; general = the text models the router uses"}


def _quota(vendor, name, endpoint, parse, now, key, call):
    key = read_key(vendor) if key is None else key
    if not key:
        return None
    try:
        reply = call(endpoint, key)
        if not isinstance(reply, dict):
            raise ValueError("invalid quota object")
        return parse(reply, now)
    except urllib.error.HTTPError as e:
        return {"error": f"{name} quota HTTP {e.code}"}
    except Exception as e:  # noqa: BLE001 - vendor failures are isolated and keys never enter error text
        return {"error": f"{name} quota: {type(e).__name__}"}


def zai_quota(now=None, key=None, call=fetch):
    return _quota("zai", "Z.ai", ZAI_ENDPOINT, zai_parse, now, key, call)


def minimax_quota(now=None, key=None, call=fetch):
    return _quota("minimax", "MiniMax", MINIMAX_ENDPOINT, minimax_parse, now, key, call)


if __name__ == "__main__":
    print(json.dumps({"zai": zai_quota(), "minimax": minimax_quota()}, indent=2))
