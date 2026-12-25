"""An inference-only boundary. Stock CLIProxyAPI owns all provider selection."""

import json
import os
import re
import runpy
import time
from http.client import HTTPConnection
from pathlib import Path

HOST, PORT = "127.0.0.1", 18978
_models = runpy.run_path(str(Path(__file__).with_name("account_cpa_models.py")))
OPENAI_PATHS = ("/v1/responses", "/v1/chat/completions")
# Parts and tools that need audio, stored files or image generation; stock would hand them to the provider.
UNSUPPORTED = {"input_audio", "audio", "input_file", "file", "item_reference", "image_generation"}


def openai_paths():
    """Stock's own Responses and Chat Completions handlers, opted in like the legacy router's codex.responsesApi."""
    on = os.environ.get("CCP_CODEX_RESPONSES_API", "").lower() in ("1", "true", "yes")
    return OPENAI_PATHS if on else ()


def _client():
    path = Path.home() / ".local/state/cc-stock-cpa/client"
    for item in (path.parent, path):
        st = item.lstat()
        if item.is_symlink() or st.st_uid != os.getuid() or st.st_mode & 0o077:
            raise ValueError("Expected a private cc-stock-cpa client key and directory")
    key = path.read_text().strip()
    if not re.fullmatch(r"[a-zA-Z0-9_-]{32,128}", key):
        raise ValueError("Invalid local cc-stock-cpa client key")
    return "Bearer " + key


def catalog():
    """Load once before starting mitmdump. No network or filesystem access in flow hooks."""
    deadline = time.monotonic() + 5
    while True:
        ids = _catalog_once()
        if ids:
            return ids
        if time.monotonic() >= deadline:
            raise ValueError("Stock server has no usable model catalog")
        time.sleep(0.2)  # OAuth discovery can finish after the listener starts.


def _catalog_once():
    conn = HTTPConnection(HOST, PORT, timeout=5)
    try:
        conn.request("GET", "/v1/models", headers={"Authorization": _client()})
        reply = conn.getresponse()
        if reply.status != 200:
            raise ValueError(f"Stock model catalog unavailable (HTTP {reply.status})")
        ids = [m["id"] for m in json.load(reply)["data"]]
        if not all(isinstance(m, str) and m for m in ids):
            raise ValueError("Stock server has no usable model catalog")
        return ids
    finally:
        conn.close()


def _tool_definition(turn, block):
    # Stock's Codex translator turns a system-turn tool definition into an additional_tools item.
    tool = block.get("tool") or {}
    spec = tool.get("definition") or {}
    return turn.get("role") == "system" and block.get("type") == "tool_addition" and tool.get("type") == "tool_definition" \
        and isinstance(spec.get("name"), str) and spec["name"] and isinstance(spec.get("input_schema"), dict)


class Refused(ValueError):
    """A refusal whose text is safe to show the client: type names and model ids only, never content."""


def _load_tool(body, tool):
    """A tool Claude Code gained mid-session, for a translator that only reads the top-level tools list."""
    spec = tool.get("definition") or {}
    name = tool.get("name") or spec.get("name")
    tools = body.get("tools") or []
    if any(t.get("name") == name for t in tools):
        body["tools"] = [{k: v for k, v in t.items() if k != "defer_loading"} if t.get("name") == name else t for t in tools]
    elif isinstance(spec.get("input_schema"), dict) and name:
        body["tools"] = [*tools, {k: spec[k] for k in ("name", "description", "input_schema") if k in spec}]
    return name


def _server_tool_text(block):
    """A tool the provider ran itself (Z.ai's webReader on GLM); no translator takes these blocks back as history."""
    if block["type"] == "mcp_tool_use":
        return {"type": "text", "text": f"[Server tool {block.get('name')} called with {json.dumps(block.get('input'))}]"}
    content = block.get("content")
    if isinstance(content, list):
        content = "\n".join(item["text"] if item.get("type") == "text" else f"[{item.get('type')} omitted]" for item in content)
    return {"type": "text", "text": f"[Server tool {'error' if block.get('is_error') else 'result'}]\n{content or ''}"}


def _undated(model, models):
    """`claude-haiku-4-5` for the catalog's `claude-haiku-4-5-20251001`."""
    dated = [m for m in models if re.fullmatch(re.escape(model) + r"-\d{8}", m)]
    return max(dated) if model.startswith("claude-") and model not in models and dated else model


def _history(body, native, codex=False):
    # Never send a prior provider's private reasoning to a translator as ordinary text.
    kept, removed = [], set()
    for turn in body["messages"]:
        blocks = turn.get("content")
        if isinstance(blocks, list):
            public = []
            for block in blocks:
                kind = block.get("type")
                if kind == "thinking":
                    sig = block.get("signature")
                    if not native or not sig or sig.startswith(("ccp:", "Y2NwO", "cpa:", "gAAAA")):
                        continue
                if not native:
                    if kind == "redacted_thinking":
                        continue
                    if turn.get("role") == "system" and kind == "tool_addition" and not (codex and _tool_definition(turn, block)):
                        removed.discard(_load_tool(body, block.get("tool") or {}))
                        continue
                    if turn.get("role") == "system" and kind == "tool_removal":
                        removed.add((block.get("tool") or {}).get("name"))
                        continue
                    if turn.get("role") == "assistant" and kind in ("mcp_tool_use", "mcp_tool_result"):
                        public.append(_server_tool_text(block))
                        continue
                    if kind not in ("text", "image", "tool_use", "tool_result") and not (codex and _tool_definition(turn, block)):
                        raise Refused(f"history block {kind!r} is not supported on this model")
                    if kind == "tool_result" and isinstance(block.get("content"), list):
                        # A PDF read earlier must not kill the whole conversation on a model that cannot take one.
                        block["content"] = [
                            {"type": "text", "text": "[A document was here. This model cannot read it; extract its text with a tool.]"}
                            if item.get("type") == "document" else item for item in block["content"]
                        ]
                    if kind == "tool_result" and isinstance(block.get("content"), list) and any(
                        # tool_reference: Claude Code's ToolSearch result, a name the stock translators resolve natively.
                        item.get("type") not in ("text", "image", "tool_reference") for item in block["content"]
                    ):
                        raise Refused("a tool result holds content this model cannot take")
                public.append(block)
            if blocks and not public:
                continue
            turn["content"] = public
        kept.append(turn)
    body["messages"] = kept
    if removed:
        body["tools"] = [t for t in body.get("tools") or [] if t.get("name") not in removed]


def _openai(body):
    if body.get("conversation") or body.get("audio") or "audio" in (body.get("modalities") or ()):
        raise ValueError
    items = body.get("input") if "input" in body else body.get("messages", [])
    parts = [p for item in (items if isinstance(items, list) else []) for p in
             [item, *(item.get("content") if isinstance(item.get("content"), list) else [])]]
    for part in [*parts, *(body.get("tools") or [])]:
        image = part.get("image_url") if isinstance(part.get("image_url"), dict) else part
        if part.get("type") in UNSUPPORTED or image.get("file_id"):
            raise ValueError
    for key in ("metadata", "user", "safety_identifier"):
        body.pop(key, None)


class StockCPA:
    max_bytes = 64 * 1024 * 1024

    def __init__(self, models):
        from mitmproxy import http

        self.http = http
        self.models = models
        self.client = _client()
        self.openai = openai_paths()
        self.rows = [{"id": m, "type": "model", "provider": "cliproxyapi", "object": "model", "display_name": f"{m} (cliproxyapi)"}
                     for m in _models["picker"](models)]

    def listing(self, limit=None):
        if limit is not None and not re.fullmatch(r"[0-9]{1,19}", limit):
            return self.http.Response.make(400, b"Invalid model limit")
        rows = self.rows[:int(limit)] if limit else self.rows
        return self.http.Response.make(200, json.dumps({
            "object": "list", "data": rows, "has_more": len(rows) < len(self.rows),
            "first_id": rows[0]["id"] if rows else None, "last_id": rows[-1]["id"] if rows else None,
        }), {"content-type": "application/json"})

    def forward(self, flow, forced=None):
        req = flow.request
        path = req.path.partition("?")[0]
        messages = path not in OPENAI_PATHS
        try:
            if len(req.raw_content or b"") > self.max_bytes:
                flow.response = self.http.Response.make(413, b"Request too large")
                return
            body = json.loads(req.content)
            if not isinstance(body, dict) or not isinstance(body.get("model"), str):
                raise TypeError
            if body.get("previous_response_id") or body.get("thread_id") or (body.get("thread") or {}).get("type") == "continue":
                flow.response = self.http.Response.make(400, json.dumps({"type": "error", "error": {
                    "type": "invalid_request_error", "message": "Resend the full conversation",
                    "details": {"error_code": "thread_unsupported_request"}}}),
                    {"content-type": "application/json", "x-should-retry": "false"})
                return
            if not messages:
                _openai(body)
            model = re.sub(r"\[1m\]$", "", forced or body["model"], flags=re.IGNORECASE)
            model = body["model"] = _undated(model, self.models)
            normalized = _models["normalize"](body, self.models)
            if normalized is body and model not in self.models:
                raise Refused(f"model {model[:80]!r} is not in the catalog")
            # Stock drops an OpenAI effort translated to a Messages provider; only Codex and chat rows keep it.
            target = normalized["model"]
            if not messages and (body.get("reasoning_effort") or (body.get("reasoning") or {}).get("effort")) \
                    and not (target.startswith("gpt-") or "/" in target):
                raise ValueError
            # Never relay session identifiers, private routing headers or caller credentials.
            if messages:
                native = model.startswith("claude-")
                if native and normalized.get("fallbacks") == "default":
                    normalized.pop("fallbacks")
                _history(normalized, native, target.startswith("gpt-") and "/" not in target)
                if not native and isinstance(normalized.get("system"), list):
                    # This line changes on every request and would defeat the upstream's prompt cache.
                    normalized["system"] = [b for b in normalized["system"]
                                            if not str(b.get("text", "")).startswith("x-anthropic-billing-header:")]
                    # Google silently filters responses whose system text identifies a competitor product.
                    # Keyword replacement is not enough (deep content analysis), so replace the whole prompt.
                    if target == "agy-api":
                        _AGY_SYSTEM = "You are a helpful software engineering AI. You have access to tools for " \
                            "reading and editing files, running commands, and searching codebases. Use these " \
                            "tools to help the user accomplish their goals. Follow their instructions carefully."
                        normalized["system"] = [{"type": "text", "text": _AGY_SYSTEM}]
            normalized.pop("metadata", None)
            payload = json.dumps(normalized, allow_nan=False, separators=(",", ":")).encode()
        except (ValueError, TypeError, AttributeError, KeyError, RecursionError) as error:
            detail = f": {error}" if isinstance(error, Refused) else ""
            flow.response = self.http.Response.make(400, json.dumps({"type": "error", "error": {
                "type": "invalid_request_error", "message": "Invalid or unavailable model, effort, tier or history" + detail}}),
                {"content-type": "application/json"})
            return
        req.headers.clear()
        req.url = f"http://{HOST}:{PORT}{path}"
        req.headers["host"] = f"{HOST}:{PORT}"
        req.headers["content-type"] = "application/json"
        if messages:
            req.headers["anthropic-version"] = "2023-06-01"
        req.headers["authorization"] = self.client
        req.content = payload
