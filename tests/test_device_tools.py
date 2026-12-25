"""Offline tests for allowlisted local tools, approvals and audit events."""

from __future__ import annotations

import asyncio
import json
import logging
import time

import pytest
from muse_cli_bridge.device.tools import DeviceTools
from muse_cli_bridge.models import ChatRequest, Chunk, Health
from muse_cli_bridge.workflow import EventLog, Workflow


class _StubEngine:
    name = "stub"

    def capabilities(self):
        return frozenset()

    async def health(self):
        return Health(status="ok")

    async def chat(self, req: ChatRequest):
        if False:  # pragma: no cover - async iterator marker
            yield Chunk(kind="final")
        return

    async def close(self):
        return None


class FakeWorkflow:
    """Only the approval surface DeviceTools uses; no engine, no network."""

    def __init__(self) -> None:
        self.approvals: dict[str, dict[str, str]] = {}
        self.counter = 0

    def request_approval(self, action, detail, fingerprint=""):
        self.counter += 1
        ident = f"apr-{self.counter}"
        self.approvals[ident] = {
            "action": action,
            "detail": detail,
            "fingerprint": fingerprint,
            "status": "pending",
        }
        return ident

    def approval_status(self, approval_id, action=None):
        record = self.approvals.get(approval_id)
        if record is None:
            return "unknown"
        if action is not None and record["action"] != action:
            return "mismatch"
        return record["status"]

    def approval_fingerprint(self, approval_id):
        record = self.approvals.get(approval_id)
        return record["fingerprint"] if record else ""

    def pending_approvals(self):
        return [
            {"approval_id": key, "action": value["action"], "detail": value["detail"]}
            for key, value in self.approvals.items()
            if value["status"] == "pending"
        ]

    async def approve(self, approval_id, decision):
        record = self.approvals[approval_id]
        record["status"] = "approved" if decision == "yes" else "denied"
        return {"approval_id": approval_id, "status": record["status"]}


def _auto_approve(get_tools):
    """Late-bound helper: the tools object is created after the callback."""

    async def approver(approval_id: str, _command: str) -> None:
        await get_tools().approve(approval_id, "yes")

    return approver


def test_read_list_and_path_containment(tmp_path):
    ws = tmp_path / "ws"
    (ws / "src").mkdir(parents=True)
    (ws / "src" / "a.py").write_text("hello\nworld\n", encoding="utf-8")
    (ws / "src" / "b.txt").write_text("not python", encoding="utf-8")
    outside = tmp_path / "secret.txt"
    outside.write_text("OUTSIDE_SECRET", encoding="utf-8")
    (ws / "escape").symlink_to(outside)

    tools = DeviceTools(ws)
    read = asyncio.run(tools.dispatch("code.read", {"path": "src/a.py"}))
    assert read["ok"] is True
    assert "hello" in read["payload"]["content"]
    assert read["payload"]["total_lines"] == 2

    listed = asyncio.run(tools.dispatch("code.list", {"pattern": "**/*.py"}))
    assert listed["payload"]["matches"] == ["src/a.py"]
    grep = asyncio.run(tools.dispatch("code.list", {"pattern": "**/*", "grep": "world"}))
    assert grep["payload"]["matches"] == ["src/a.py"]

    for path in ("../secret.txt", "escape", str(outside)):
        denied = asyncio.run(tools.dispatch("code.read", {"path": path}))
        assert denied == {"ok": False, "error": "path_outside_workspace"}, path

    asyncio.run(tools.close())


def test_mutating_tools_require_approval_and_are_audited(tmp_path):
    ws = tmp_path / "ws"
    ws.mkdir()
    log = EventLog(tmp_path / "events.jsonl")
    tools = DeviceTools(ws, event_log=log)
    secret = "SECRET_PARAMETER_VALUE"

    denied = asyncio.run(tools.dispatch("code.write", {"path": "x.txt", "content": secret}))
    assert denied == {"ok": False, "error": "approval_required"}
    assert not (ws / "x.txt").exists()
    denied_run = asyncio.run(tools.dispatch("system.run", {"command": "echo " + secret}))
    assert denied_run == {"ok": False, "error": "approval_required"}

    workflow = FakeWorkflow()
    approved_tools = DeviceTools(
        ws,
        workflow=workflow,
        event_log=log,
        on_approval=_auto_approve(lambda: approved_tools),
        approval_wait_s=1,
    )
    written = asyncio.run(
        approved_tools.dispatch("code.write", {"path": "x.txt", "content": secret})
    )
    assert written["ok"] is True
    assert (ws / "x.txt").read_text(encoding="utf-8") == secret
    assert (ws / "x.txt").stat().st_mode & 0o777 == 0o600

    ran = asyncio.run(
        approved_tools.dispatch("system.run", {"command": "printf approved", "timeout_ms": 5000})
    )
    assert ran["ok"] is True
    assert ran["payload"]["stdout"] == "approved"
    assert workflow.counter == 2

    events = log.replay()
    kinds = [event["kind"] for event in events]
    assert "device.approval_requested" in kinds
    assert "device.approval_granted" in kinds
    assert sum(kind == "device.tool" for kind in kinds) == 4
    dumped = json.dumps(events)
    assert secret not in dumped, "audit must not carry parameter values"
    asyncio.run(approved_tools.close())


def test_denied_and_timed_out_approvals(tmp_path):
    ws = tmp_path / "ws"
    ws.mkdir()
    workflow = FakeWorkflow()
    tools = DeviceTools(
        ws,
        workflow=workflow,
        on_approval=lambda ident, _cmd: tools.approve(ident, "no"),
    )
    denied = asyncio.run(tools.dispatch("code.write", {"path": "a", "content": "b"}))
    assert denied == {"ok": False, "error": "approval_denied"}
    assert not (ws / "a").exists()

    slow = DeviceTools(ws, workflow=FakeWorkflow(), approval_wait_s=0.01)
    timed_out = asyncio.run(slow.dispatch("code.edit", {"path": "a", "old_string": "x"}))
    assert timed_out == {"ok": False, "error": "approval_timeout"}
    asyncio.run(tools.close())
    asyncio.run(slow.close())


def test_real_workflow_approval_is_used(tmp_path):
    ws = tmp_path / "ws"
    ws.mkdir()
    log = EventLog(tmp_path / "events.jsonl")
    workflow = Workflow(_StubEngine(), log, workdir=ws)
    holder: list[DeviceTools] = []

    async def approver(approval_id: str, _command: str) -> None:
        await holder[0].approve(approval_id, "yes")

    tools = DeviceTools(ws, workflow=workflow, event_log=log, on_approval=approver)
    holder.append(tools)
    result = asyncio.run(tools.dispatch("code.write", {"path": "real.txt", "content": "ok"}))
    assert result["ok"] is True
    assert (ws / "real.txt").read_text(encoding="utf-8") == "ok"
    kinds = [event["kind"] for event in log.replay()]
    assert "approval.approved" in kinds
    assert "device.approval_granted" in kinds
    asyncio.run(tools.close())


def test_background_shell_output_kill_and_list(tmp_path):
    ws = tmp_path / "ws"
    ws.mkdir()
    workflow = FakeWorkflow()
    tools = DeviceTools(
        ws, workflow=workflow, on_approval=_auto_approve(lambda: tools), approval_wait_s=1
    )

    async def scenario() -> None:
        started = await tools.dispatch(
            "system.run",
            {"command": "echo first; sleep 0.2; echo second", "background": True},
        )
        assert started["ok"] is True
        shell_id = started["payload"]["id"]
        assert shell_id.startswith("bg")

        output = await tools.dispatch("shell.output", {"shell_id": shell_id, "wait_s": 2})
        assert output["ok"] is True
        assert "first" in output["payload"]["output"]
        assert "second" in output["payload"]["output"]

        listing = await tools.dispatch("shell.list", {})
        assert any(shell["id"] == shell_id for shell in listing["payload"]["shells"])

        killed = await tools.dispatch("shell.kill", {"shell_id": shell_id})
        assert killed["ok"] is True
        assert killed["payload"]["killed"] is True

    asyncio.run(scenario())
    asyncio.run(tools.close())


def test_shell_timeout_and_command_validation(tmp_path):
    ws = tmp_path / "ws"
    ws.mkdir()
    tools = DeviceTools(
        ws, workflow=FakeWorkflow(), on_approval=_auto_approve(lambda: tools), approval_wait_s=1
    )
    started = time.monotonic()
    result = asyncio.run(
        tools.dispatch("system.run", {"command": "sleep 5", "timeout_ms": 1000})
    )
    assert result["ok"] is True
    assert result["payload"]["killed"] is True
    assert time.monotonic() - started < 3.5

    escaped = asyncio.run(
        tools.dispatch("system.run", {"command": "echo hi", "cwd": "../"})
    )
    assert escaped == {"ok": False, "error": "path_outside_workspace"}
    asyncio.run(tools.close())


def test_size_caps(tmp_path):
    ws = tmp_path / "ws"
    ws.mkdir()
    tools = DeviceTools(
        ws, workflow=FakeWorkflow(), on_approval=_auto_approve(lambda: tools), approval_wait_s=1
    )
    huge = "x" * (2 * 1024 * 1024 + 1)
    result = asyncio.run(tools.dispatch("code.write", {"path": "big", "content": huge}))
    assert result == {"ok": False, "error": "file_too_large"}
    assert not (ws / "big").exists()

    (ws / "big").write_bytes(b"y" * (2 * 1024 * 1024 + 1))
    read = asyncio.run(tools.dispatch("code.read", {"path": "big"}))
    assert read == {"ok": False, "error": "file_too_large"}
    asyncio.run(tools.close())


def test_no_parameter_values_in_logs(tmp_path, caplog):
    ws = tmp_path / "ws"
    ws.mkdir()
    tools = DeviceTools(ws)
    marker = "TOP_SECRET_VALUE_9281"
    with caplog.at_level(logging.DEBUG):
        asyncio.run(tools.dispatch("code.read", {"path": marker}))
        asyncio.run(tools.dispatch("code.list", {"grep": marker}))
    assert marker not in caplog.text
    asyncio.run(tools.close())


@pytest.fixture(autouse=True)
def _isolated_approval_home(tmp_path, monkeypatch):
    """These tests assume the default on-request posture, not the operator's."""
    home = tmp_path / "home"
    home.mkdir(exist_ok=True)
    monkeypatch.setenv("HOME", str(home))
