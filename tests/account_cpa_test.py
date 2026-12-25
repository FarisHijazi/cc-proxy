"""The stock CLIProxyAPI boundary: what a history may hold, which ids resolve and what a refusal says."""

import json
import runpy
from pathlib import Path

import pytest
from mitmproxy.test import tflow, tutils

SCRIPTS = Path(__file__).resolve().parents[1] / "scripts"
CPA = runpy.run_path(str(SCRIPTS / "account_cpa.py"))
MODELS = ["glm-5.4", "deepseek-v4.1-flash-1214", "gpt-6.1-sol", "claude-haiku-4-5-20251001"]


@pytest.fixture
def forward(monkeypatch):
    monkeypatch.setitem(CPA["StockCPA"].__init__.__globals__, "_client", lambda: "Bearer test")
    stock = CPA["StockCPA"](MODELS)

    def send(model, messages=(), tools=()):
        body = {"model": model, "max_tokens": 8, "tools": list(tools), "messages": [{"role": "user", "content": "hi"}, *messages]}
        flow = tflow.tflow(req=tutils.treq(method=b"POST", path=b"/v1/messages", content=json.dumps(body).encode()))
        stock.forward(flow)
        return flow
    return send


@pytest.mark.parametrize("model", ["glm-5.4", "deepseek-v4.1-flash-1214"])
@pytest.mark.parametrize("tool", [
    {"type": "tool_definition", "definition": {"name": "Yield", "description": "d", "input_schema": {"type": "object"}}},
    {"type": "tool_reference", "name": "Yield"}])
def test_tool_gained_mid_session_does_not_kill_the_conversation(forward, model, tool):
    """Claude Code records a new tool as a system-turn tool_addition; it stays in the history for good."""
    tools = [{"name": "Read", "input_schema": {"type": "object"}}]
    if tool["type"] == "tool_reference":
        tools.append({"name": "Yield", "defer_loading": True, "input_schema": {"type": "object"}})
    flow = forward(model, [{"role": "system", "content": [{"type": "tool_addition", "tool": tool}]}] * 2, tools)
    assert flow.response is None, flow.response and flow.response.content
    sent = json.loads(flow.request.content)
    assert [t["name"] for t in sent["tools"]] == ["Read", "Yield"] and "defer_loading" not in sent["tools"][1]
    assert "tool_addition" not in json.dumps(sent["messages"])


@pytest.mark.parametrize("model", ["glm-5.4", "deepseek-v4.1-flash-1214", "gpt-6.1-sol"])
def test_tool_lost_mid_session_does_not_kill_the_conversation(forward, model):
    """Reopening a chat under another account drops tools; Claude Code records each as a tool_removal."""
    def change(kind, name):
        return {"role": "system", "content": [{"type": kind, "tool": {"type": "tool_reference", "name": name}}]}
    tools = [{"name": name, "input_schema": {"type": "object"}} for name in ("Read", "Yield", "Back")]
    flow = forward(model, [change("tool_removal", "Yield"), change("tool_removal", "Back"), change("tool_addition", "Back")], tools)
    assert flow.response is None, flow.response and flow.response.content
    sent = json.loads(flow.request.content)
    assert [t["name"] for t in sent["tools"]] == ["Read", "Back"]
    assert "tool_removal" not in json.dumps(sent["messages"])


@pytest.mark.parametrize("model", ["glm-5.4", "deepseek-v4.1-flash-1214", "gpt-6.1-sol"])
def test_provider_run_tool_stays_in_the_history_as_text(forward, model):
    """GLM answers with mcp_tool_use / mcp_tool_result for the web reader Z.ai runs; Claude Code sends them back."""
    flow = forward(model, [{"role": "assistant", "content": [
        {"type": "mcp_tool_use", "id": "c1", "name": "webReader", "server_name": "web_reader", "input": {"url": "https://example.com"}},
        {"type": "mcp_tool_result", "tool_use_id": "c1", "content": [{"type": "text", "text": "page text"}]},
        {"type": "mcp_tool_result", "tool_use_id": "c2", "content": [{"type": "text", "text": "timed out"}], "is_error": True}]},
        {"role": "user", "content": "go on"}])
    assert flow.response is None, flow.response and flow.response.content
    blocks = json.loads(flow.request.content)["messages"][1]["content"]
    assert [b["type"] for b in blocks] == ["text"] * 3
    assert "webReader" in blocks[0]["text"] and "example.com" in blocks[0]["text"]
    assert "page text" in blocks[1]["text"] and "error" in blocks[2]["text"]


def test_undated_claude_id_resolves_to_the_dated_one(forward):
    assert json.loads(forward("claude-haiku-4-5").request.content)["model"] == "claude-haiku-4-5-20251001"


def test_refusal_names_its_cause(forward):
    assert b"unknown-model" in forward("unknown-model").response.content
    refused = forward("glm-5.4", [{"role": "user", "content": [{"type": "mystery", "data": "secret-canary"}]}]).response
    assert refused.status_code == 400 and b"mystery" in refused.content and b"canary" not in refused.content


def test_catalog_lists_the_current_claude_models():
    ids = {m["id"] for m in json.loads((SCRIPTS / "cpa-models-8.1.27.json").read_text())["claude"]}
    assert {"claude-opus-5-6", "claude-sonnet-5-6", "claude-haiku-5-5", "claude-fable-5-2"} <= ids
