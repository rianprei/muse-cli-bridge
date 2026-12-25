"""Tests for the six new MCP workflow tools and the 16-tool surface (Task 6).

The workflow and the bridge are injected fakes: no network, no CLI subprocess
and no secret value in any assertion.
"""

from __future__ import annotations

import asyncio
import json

from muse_cli_bridge.workflow import EventLog

EXPECTED_16 = [
    "muse_status",
    "muse_chat",
    "muse_new_chat",
    "muse_read_last",
    "muse_goals",
    "muse_ideas",
    "muse_feed",
    "muse_generate_image",
    "muse_generate_video",
    "muse_doctor",
    "muse_plan",
    "muse_grill",
    "muse_goal",
    "muse_replay",
    "muse_approve",
    "muse_raw",
]


class FakeWorkflow:
    def __init__(self) -> None:
        self.calls: list[tuple] = []

    async def plan(self, prompt: str) -> str:
        self.calls.append(("plan", prompt))
        return "PLAN:" + prompt

    async def grill(self, plan_text: str) -> str:
        self.calls.append(("grill", plan_text))
        return "GRILL:" + plan_text

    async def goal(self, title: str) -> dict:
        self.calls.append(("goal", title))
        return {"title": title, "status": "ok"}

    async def approve(self, approval_id: str, decision: str) -> dict:
        self.calls.append(("approve", approval_id, decision))
        return {"approval_id": approval_id, "status": "approved"}


class FakeBridge:
    def __init__(self, response: dict | None = None) -> None:
        self.frames: list[dict] = []
        self.response = response

    async def handle(self, frame: dict) -> dict:
        self.frames.append(frame)
        if self.response is not None:
            return self.response
        # Echo the id we were given so the test proves round-trip pass-through.
        return {
            "id": frame.get("id"),
            "result": {
                "status": "pending",
                "approval_id": frame["params"].get("approval_id", "apr-1"),
            },
        }


def _build(**kwargs):
    from muse_cli_bridge.adapters.mcp import MCPServer

    return MCPServer(router=None, engines={}, **kwargs)


def _call(name: str, arguments: dict | None = None, rid: int = 1) -> dict:
    params: dict = {"name": name}
    if arguments is not None:
        params["arguments"] = arguments
    return {"jsonrpc": "2.0", "id": rid, "method": "tools/call", "params": params}


def _text(resp: dict) -> str:
    return resp["result"]["content"][0]["text"]


# --- 16 tool surface -----------------------------------------------------------


def test_tools_list_has_exact_sixteen_names():
    server = _build()
    resp = asyncio.run(server.handle({"jsonrpc": "2.0", "id": 1, "method": "tools/list"}))
    tools = resp["result"]["tools"]
    assert [tool["name"] for tool in tools] == EXPECTED_16
    assert len(tools) == 16
    assert len(server.registry.list()) == 16
    for tool in tools:
        assert tool["inputSchema"]["type"] == "object"
        assert tool["description"]
    json.dumps(resp)


# --- workflow tools ------------------------------------------------------------


def test_plan_grill_and_goal_tools():
    workflow = FakeWorkflow()
    server = _build(workflow=workflow)

    resp = asyncio.run(server.handle(_call("muse_plan", {"prompt": "ship it"})))
    assert _text(resp) == "PLAN:ship it"
    resp = asyncio.run(server.handle(_call("muse_grill", {"plan_text": "P"})))
    assert _text(resp) == "GRILL:P"
    resp = asyncio.run(server.handle(_call("muse_goal", {"title": "G"})))
    assert json.loads(_text(resp))["title"] == "G"

    assert workflow.calls == [("plan", "ship it"), ("grill", "P"), ("goal", "G")]


def test_replay_tool(tmp_path):
    log = EventLog(tmp_path / "events.jsonl")
    log.append("plan.requested", payload={"prompt_chars": 3})
    server = _build(event_log=log)

    resp = asyncio.run(server.handle(_call("muse_replay", {})))
    events = json.loads(_text(resp))["events"]
    assert [event["kind"] for event in events] == ["plan.requested"]


def test_approve_tool():
    workflow = FakeWorkflow()
    server = _build(workflow=workflow)
    resp = asyncio.run(
        server.handle(_call("muse_approve", {"approval_id": "apr-1", "decision": "yes"}))
    )
    assert json.loads(_text(resp))["status"] == "approved"
    assert workflow.calls == [("approve", "apr-1", "yes")]


def test_workflow_unavailable_is_a_fixed_error():
    server = _build()
    resp = asyncio.run(server.handle(_call("muse_plan", {"prompt": "x"})))
    assert resp["result"]["isError"] is True
    assert _text(resp) == "workflow unavailable"


# --- muse_raw goes through the same approval gate ------------------------------


def test_raw_delegates_to_bridge_with_approval_id():
    bridge = FakeBridge()
    server = _build(bridge=bridge)
    resp = asyncio.run(
        server.handle(
            _call(
                "muse_raw",
                {
                    "method": "chat.history",
                    "body": {"limit": 1},
                    "params": {},
                    "approval_id": "apr-9",
                },
            )
        )
    )
    frame = bridge.frames[0]
    assert frame["method"] == "raw"  # the bridge's own handle() gate runs
    assert frame["params"]["approval_id"] == "apr-9"
    assert frame["params"]["method"] == "chat.history"
    assert json.loads(_text(resp))["approval_id"] == "apr-9"


def test_raw_without_bridge_is_fixed_error():
    server = _build()
    resp = asyncio.run(server.handle(_call("muse_raw", {"method": "chat.history"})))
    assert resp["result"]["isError"] is True
    assert _text(resp) == "bridge unavailable"


def test_raw_error_never_leaks_secret():
    secret = "SECRET_RAW_LEAK_77"
    bridge = FakeBridge(
        response={"id": 1, "error": {"code": -32000, "message": f"gateway token={secret}"}}
    )
    server = _build(bridge=bridge)
    resp = asyncio.run(server.handle(_call("muse_raw", {"method": "chat.history"})))
    assert resp["result"]["isError"] is True
    payload = json.dumps(resp)
    assert secret not in payload
    assert "SECRET_RAW" not in payload
