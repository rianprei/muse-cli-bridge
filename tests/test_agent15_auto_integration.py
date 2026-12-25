"""Agent 15: cross-module integration of auto approval mode with the device link."""

from __future__ import annotations

import asyncio
import json
import time
from pathlib import Path

import pytest
from muse_cli_bridge.device import tools as device_tools
from muse_cli_bridge.device.dedupe import DedupeJournal
from muse_cli_bridge.device.framing import (
    ControlMessageDecoder,
    decode_service,
    decode_service_frame,
    decode_transport_frame,
)
from muse_cli_bridge.device.link import DeviceLink
from muse_cli_bridge.device.tools import DeviceTools
from muse_cli_bridge.models import ChatRequest, Chunk, Health
from muse_cli_bridge.tui_bridge import TuiBridge
from muse_cli_bridge.workflow import EventLog, Workflow


class StubEngine:
    name = "stub"

    def capabilities(self):
        return frozenset()

    async def health(self):
        return Health(status="ok")

    async def chat(self, request: ChatRequest):
        if False:  # pragma: no cover - async iterator marker
            yield Chunk(kind="final")
        return

    async def close(self):
        return None


class FakeTransport:
    def __init__(self) -> None:
        self.sent: list[bytes] = []

    async def connect(self, vm_id: str, token: str) -> None:
        return None

    async def send_frames(self, frames: list[bytes]) -> None:
        self.sent.extend(frames)

    async def recv_frame(self, timeout: float | None = None) -> dict | None:
        return None

    async def close(self) -> None:
        return None


class CountingTools:
    def __init__(self) -> None:
        self.calls: list[tuple[str | None, str, dict]] = []

    async def dispatch(self, command, params, *, invoke_id=None):
        self.calls.append((invoke_id, command, params))
        return {"ok": True, "payload": {"seen": len(self.calls)}}

    async def close(self) -> None:
        return None


def results(transport: FakeTransport) -> list[dict]:
    decoder = ControlMessageDecoder()
    out: list[dict] = []
    for frame in transport.sent:
        _ident, _index, _count, record = decode_transport_frame(frame)
        _service, service_frame = decode_service(record)
        out.extend(decoder.feed(decode_service_frame(service_frame)["body"]))
    return [item for item in out if item.get("method") == "link.result"]


async def until(predicate, timeout_s: float = 2.0) -> None:
    deadline = time.monotonic() + timeout_s
    while time.monotonic() < deadline:
        if predicate():
            return
        await asyncio.sleep(0.002)
    pytest.fail("condition not met in time")


def make_link(tools, journal: DedupeJournal) -> tuple[DeviceLink, FakeTransport]:
    transport = FakeTransport()
    link = DeviceLink(
        {"vm_id": "vm-test", "vm_auth_token": "NOT_A_REAL_TOKEN"},
        "homelink-test",
        transport=transport,
        tools=tools,
        platform_name="linux",
        journal=journal,
    )
    link._registered.set()
    return link, transport


def invoke(invoke_id: str, params: dict) -> dict:
    return {
        "id": invoke_id,
        "type": "req",
        "method": "link.invoke",
        "command": "code.write",
        "params": params,
    }


def test_bridge_auto_switch_reaches_live_daemon_and_dedupes_replay(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    home = tmp_path / "home"
    home.mkdir()
    monkeypatch.setenv("HOME", str(home))
    ws = tmp_path / "ws"
    ws.mkdir()
    monkeypatch.setattr(device_tools, "load_workspace_roots", lambda *_a, **_k: (ws,))

    log = EventLog(tmp_path / "events.jsonl")
    workflow = Workflow(StubEngine(), log)

    def no_human(_approval_id: str, _command: str) -> None:
        raise AssertionError("auto mode must never ask a human")

    tools = DeviceTools(
        workflow=workflow,
        event_log=log,
        on_approval=no_human,
        config_backed=True,
    )
    assert tools.approval_mode() == "on-request"

    async def scenario() -> None:
        bridge = TuiBridge(cli_runner=object(), gateway_methods=frozenset(), device_tools=tools)
        switched = await bridge.handle(
            {"id": 1, "method": "device.mode", "params": {"mode": "auto"}}
        )
        assert switched["result"] == {"mode": "auto"}
        current = await bridge.handle({"id": 2, "method": "device.mode", "params": {}})
        assert current["result"] == {"mode": "auto"}

        journal_path = tmp_path / "dedupe.json"
        link, transport = make_link(tools, DedupeJournal(journal_path))
        content = "héllo 世界 🚀 AUTO_SANDBOX_MARKER"
        link._dispatch_invoke(
            invoke(
                "inv-auto-1",
                {
                    "path": "note.txt",
                    "content": content,
                    "approval_mode": "on-request",  # a remote invoke cannot switch mode
                },
            )
        )
        await until(lambda: bool(results(transport)))
        assert results(transport)[0]["ok"] is True
        assert results(transport)[0]["id"] == "inv-auto-1"
        assert (ws / "note.txt").read_text(encoding="utf-8") == content
        assert tools.approval_mode() == "auto"

        events = log.replay()
        assert not [event for event in events if event["kind"] == "approval.requested"]
        auto = [event for event in events if event["kind"] == "approval.auto_granted"]
        assert len(auto) == 1
        assert auto[0]["payload"] == {"action": "device.code.write"}
        assert "AUTO_SANDBOX_MARKER" not in json.dumps(events)
        assert DedupeJournal(journal_path).seen("inv-auto-1") is True

        # A second link (a replica after restart) must not execute the mutating
        # invoke again, even with a different tool instance.
        replay_tools = CountingTools()
        replay_link, replay_transport = make_link(replay_tools, DedupeJournal(journal_path))
        replay_link._dispatch_invoke(invoke("inv-auto-1", {"path": "x", "content": "y"}))
        await until(lambda: bool(results(replay_transport)))
        assert results(replay_transport)[0]["error"] == "already_completed"
        assert replay_tools.calls == []

    asyncio.run(scenario())


def test_unicode_invoke_id_is_durable_across_replicas_in_auto_mode(tmp_path) -> None:
    ws = tmp_path / "ws"
    ws.mkdir()
    log = EventLog(tmp_path / "events.jsonl")
    workflow = Workflow(StubEngine(), log)
    tools = DeviceTools(
        ws,
        workflow=workflow,
        event_log=log,
        approval_mode="auto",
        on_approval=lambda *_a: pytest.fail("auto mode must never ask a human"),
    )
    journal_path = tmp_path / "dedupe.json"
    invoke_id = "inv-ü-🚀-42"

    async def scenario() -> None:
        link, transport = make_link(tools, DedupeJournal(journal_path))
        link._dispatch_invoke(invoke(invoke_id, {"path": "u.txt", "content": "ü🚀"}))
        await until(lambda: bool(results(transport)))
        assert results(transport)[0]["id"] == invoke_id
        assert results(transport)[0]["ok"] is True
        assert (ws / "u.txt").read_text(encoding="utf-8") == "ü🚀"
        assert invoke_id in journal_path.read_text(encoding="utf-8")

        replay_tools = CountingTools()
        replay_link, replay_transport = make_link(replay_tools, DedupeJournal(journal_path))
        replay_link._dispatch_invoke(invoke(invoke_id, {"path": "v.txt", "content": "z"}))
        await until(lambda: bool(results(replay_transport)))
        assert results(replay_transport)[0]["id"] == invoke_id
        assert results(replay_transport)[0]["error"] == "already_completed"
        assert replay_tools.calls == []
        assert not (ws / "v.txt").exists()

    asyncio.run(scenario())
