"""Tests for the tool registry and hooks (Task 6).

Everything is offline: hooks are registered as in-process callables and enabled
through a temporary ``hooks.yaml``. No secret value ever appears in an
assertion.
"""

from __future__ import annotations

import asyncio
import json

import pytest
from muse_cli_bridge.tools import (
    MCP_TOOL_SPECS,
    TOOL_NAMES,
    Hooks,
    Tool,
    ToolRegistry,
    build_tool_registry,
)


def _schema(properties: dict | None = None) -> dict:
    return {"type": "object", "properties": properties or {}}


# --- Tool value object ---------------------------------------------------------


def test_tool_validates_inputs_and_exposes_mcp_shape():
    async def handler(args):
        return "ok"

    tool = Tool(name="demo_tool", description="Demo tool", input_schema=_schema(), handler=handler)
    assert tool.to_mcp() == {
        "name": "demo_tool",
        "description": "Demo tool",
        "inputSchema": _schema(),
    }

    with pytest.raises(ValueError):
        Tool(name="Bad-Name", description="x", input_schema=_schema(), handler=handler)
    with pytest.raises(ValueError):
        Tool(name="ok", description="", input_schema=_schema(), handler=handler)
    with pytest.raises(ValueError):
        Tool(name="ok", description="x", input_schema={"type": "string"}, handler=handler)
    with pytest.raises(ValueError):
        Tool(name="ok", description="x", input_schema=_schema(), handler=None)


# --- Registry dispatch and hook ordering --------------------------------------


def test_registry_dispatch_and_pre_post_ordering(tmp_path):
    path = tmp_path / "hooks.yaml"
    path.write_text("pre_tool: [audit]\npost_tool: [audit]\n", encoding="utf-8")
    hooks = Hooks(path)
    order: list[str] = []
    hooks.register("pre_tool", "audit", lambda **ctx: order.append("pre:" + ctx["tool"]))
    hooks.register("post_tool", "audit", lambda **ctx: order.append("post:" + ctx["tool"]))

    registry = ToolRegistry(hooks=hooks)

    async def handler(args):
        order.append("handler")
        return "result"

    registry.register(Tool(name="demo", description="Demo", input_schema=_schema(), handler=handler))
    result = asyncio.run(registry.call("demo", {"x": 1}))
    assert result == "result"
    assert order == ["pre:demo", "handler", "post:demo"]


def test_registry_rejects_duplicate_and_unknown():
    registry = ToolRegistry()

    async def handler(args):
        return None

    registry.register(Tool(name="one", description="One", input_schema=_schema(), handler=handler))
    with pytest.raises(ValueError):
        registry.register(
            Tool(name="one", description="Again", input_schema=_schema(), handler=handler)
        )
    with pytest.raises(KeyError):
        asyncio.run(registry.call("missing", {}))


def test_hooks_are_best_effort_and_never_raise(tmp_path):
    broken = tmp_path / "broken.yaml"
    broken.write_text("pre_tool: [::not valid yaml\n", encoding="utf-8")
    hooks = Hooks(broken)
    assert hooks.names("pre_tool") == []
    asyncio.run(hooks.run("pre_tool", tool="x"))  # no exception

    missing = Hooks(tmp_path / "does-not-exist.yaml")
    assert missing.names("post_tool") == []
    asyncio.run(missing.run("post_tool", tool="x"))

    # A configured name with no registered handler is skipped, not an error.
    unknown = tmp_path / "unknown.yaml"
    unknown.write_text("pre_tool: [not_registered]\n", encoding="utf-8")
    h = Hooks(unknown)
    asyncio.run(h.run("pre_tool", tool="x"))


def test_hooks_receive_sanitized_arguments(tmp_path):
    path = tmp_path / "hooks.yaml"
    path.write_text("pre_tool: [audit]\n", encoding="utf-8")
    hooks = Hooks(path)
    seen: dict = {}
    hooks.register("pre_tool", "audit", lambda **ctx: seen.update(ctx["arguments"]))
    registry = ToolRegistry(hooks=hooks)

    async def handler(args):
        return "ok"

    registry.register(Tool(name="demo", description="Demo", input_schema=_schema(), handler=handler))
    asyncio.run(registry.call("demo", {"api_key": "SUPERSECRET_HOOK", "message": "hi"}))
    assert "api_key" not in seen
    assert "SUPERSECRET_HOOK" not in json.dumps(seen)


def test_on_event_hook_fires_with_event_context(tmp_path):
    path = tmp_path / "hooks.yaml"
    path.write_text("on_event: [audit]\n", encoding="utf-8")
    hooks = Hooks(path)
    seen: list[tuple[str, dict]] = []
    hooks.register("on_event", "audit", lambda **ctx: seen.append((ctx["kind"], ctx["payload"])))
    asyncio.run(hooks.emit("tool.called", {"tool": "demo", "api_key": "NOPE"}))
    assert seen == [("tool.called", {"tool": "demo"})]


# --- Registry is the single source for MCP + CLI ------------------------------


def test_registry_is_single_source_for_sixteen_tools():
    assert len(MCP_TOOL_SPECS) == 16
    assert len(TOOL_NAMES) == 16
    assert len(set(TOOL_NAMES)) == 16

    async def dispatch(name, args):
        return name

    registry = build_tool_registry(dispatch)
    assert registry.names() == list(TOOL_NAMES)
    for tool in registry.list():
        assert tool.to_mcp()["inputSchema"]["type"] == "object"
        assert tool.to_mcp()["description"]
