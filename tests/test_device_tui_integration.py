"""Offline integration: the bridge child owns device approvals for the TUI."""

from __future__ import annotations

import asyncio
import json
from pathlib import Path
from typing import Any

import muse_cli_bridge.__main__ as bridge_main
from muse_cli_bridge.device.lock import DeviceDaemonLock
from muse_cli_bridge.models import ChatRequest, Chunk, Health
from muse_cli_bridge.tui_bridge import (
    DEVICE_UNKNOWN_APPROVAL,
    TuiBridge,
)
from muse_cli_bridge.workflow import EventLog, Workflow

SECRET = "SUPERSECRET_TOKEN_VALUE_9281"


class StubEngine:
    name = "stub"

    def capabilities(self) -> frozenset[str]:
        return frozenset()

    async def health(self) -> Health:
        return Health(status="ok")

    async def chat(self, req: ChatRequest):
        if False:  # pragma: no cover - async iterator marker
            yield Chunk(kind="final")
        return

    async def close(self) -> None:
        return None


class NoRunner:
    async def run(self, *_args: Any, **_kwargs: Any) -> dict:
        raise AssertionError("device methods must never delegate to a CLI child")


def make_bridge(tmp_path: Path, sink: list[dict]) -> tuple[TuiBridge, Workflow]:
    log = EventLog(tmp_path / "events.jsonl")
    workflow = Workflow(
        StubEngine(),
        log,
        approval_path=tmp_path / "approvals.json",
        workdir=tmp_path,
    )
    bridge = TuiBridge(
        engine=StubEngine(),
        cli_runner=NoRunner(),
        event_log=log,
        workflow=workflow,
        gateway_methods=frozenset(),
        event_sink=sink.append,
    )
    return bridge, workflow


def call(bridge: TuiBridge, rid: int, method: str, params: dict | None = None) -> dict:
    return asyncio.run(bridge.handle({"id": rid, "method": method, "params": params or {}}))


def test_bridge_registers_pending_approval_and_tui_grants_it(tmp_path):
    sink: list[dict] = []
    bridge, workflow = make_bridge(tmp_path, sink)

    # The bridge child registers a real pending approval (no subprocess).
    registered = call(
        bridge,
        1,
        "request_approval",
        {"action": "device.system.run", "detail": f"shell command in /tmp: TOKEN={SECRET} npm test"},
    )
    approval_id = registered["result"]["approval_id"]
    assert registered["result"]["status"] == "pending"

    # The TUI's hidden method returns the FULL redacted detail.
    listed = call(bridge, 2, "device_approvals")
    approvals = listed["result"]["approvals"]
    assert approvals[0]["approval_id"] == approval_id
    assert "shell command in /tmp" in approvals[0]["detail"]
    assert SECRET not in json.dumps(listed)

    granted = call(bridge, 3, "device_approve", {"approval_id": approval_id, "decision": "yes"})
    assert granted["result"]["status"] == "approved"
    assert granted["result"]["approval_id"] == approval_id
    assert workflow.approval_status(approval_id) == "approved"
    assert call(bridge, 4, "device_approvals")["result"]["approvals"] == []


def test_tui_denies_by_exact_id_and_rejects_unknown(tmp_path):
    bridge, workflow = make_bridge(tmp_path, [])
    first = call(
        bridge, 1, "request_approval", {"action": "device.code.write", "detail": "write a.txt"}
    )["result"]["approval_id"]
    second = call(
        bridge, 2, "request_approval", {"action": "device.code.edit", "detail": "edit b.txt"}
    )["result"]["approval_id"]

    denied = call(bridge, 3, "device_approve", {"approval_id": second, "decision": "deny"})
    assert denied["result"]["status"] == "denied"
    assert workflow.approval_status(first) == "pending"
    assert workflow.approval_status(second) == "denied"

    unknown = call(bridge, 4, "device_approve", {"approval_id": "apr-9999", "decision": "yes"})
    assert unknown["error"] == DEVICE_UNKNOWN_APPROVAL
    invalid = call(bridge, 5, "device_approve", {"approval_id": 42, "decision": "yes"})
    assert "error" in invalid and "42" not in json.dumps(invalid)


def test_device_status_is_boolean_only(monkeypatch, tmp_path):
    bridge, _workflow = make_bridge(tmp_path, [])
    monkeypatch.setattr(
        "muse_cli_bridge.device.auth.DeviceAuth.status",
        lambda self: {"enrolled": True, "vm_ready": True},
        raising=False,
    )
    monkeypatch.setattr(
        "muse_cli_bridge.devices.DeviceManager.status",
        lambda self: {"registered": False, "device_id": "dev-SECRET"},
        raising=False,
    )
    monkeypatch.setattr(DeviceDaemonLock, "running", staticmethod(lambda *_a, **_k: True))
    result = call(bridge, 1, "device_status")["result"]
    assert result == {"enrolled": True, "online": True, "local_register": False}
    assert SECRET not in json.dumps(result)


def test_approval_channel_emits_redacted_detail_to_tui(tmp_path):
    sink: list[dict] = []
    bridge, workflow = make_bridge(tmp_path, sink)
    approval_id = workflow.request_approval(
        "device.system.run", f"shell command in /tmp: TOKEN={SECRET} echo done"
    )
    asyncio.run(bridge_main._tui_approval_channel(bridge, workflow)(approval_id, "system.run"))
    assert len(sink) == 1
    event = sink[0]
    assert event["event"] == "device.approval"
    assert "shell command in /tmp" in event["data"]["detail"]
    assert SECRET not in json.dumps(event)


def test_daemon_lock_lifecycle_and_stale_pid(monkeypatch, tmp_path):
    path = tmp_path / "device-daemon.lock"
    lock = DeviceDaemonLock(path, node_id="homelink-abc")
    assert lock.acquire() is True
    assert DeviceDaemonLock.running(path) is True
    assert json.loads(path.read_text())["node_id"] == "homelink-abc"
    assert path.stat().st_mode & 0o777 == 0o600
    # A second lock (different file description) cannot claim the same path.
    assert DeviceDaemonLock(path, node_id="homelink-abc").acquire() is False
    lock.release()
    assert DeviceDaemonLock.running(path) is False

    # A live foreign pid means fail-soft, without killing anything.
    path.write_text(json.dumps({"pid": 1, "node_id": "homelink-abc"}), encoding="utf-8")
    monkeypatch.setattr(DeviceDaemonLock, "_alive", staticmethod(lambda pid: pid == 1))
    assert DeviceDaemonLock(path, node_id="homelink-abc").acquire() is False
    assert json.loads(path.read_text())["pid"] == 1

    # A stale pid is replaced.
    monkeypatch.setattr(DeviceDaemonLock, "_alive", staticmethod(lambda pid: False))
    stale = DeviceDaemonLock(path, node_id="homelink-abc")
    assert stale.acquire() is True
    stale.release()


def test_embedded_daemon_is_started_and_cleaned_up(tmp_path):
    started = asyncio.Event()

    class FakeLink:
        def __init__(self) -> None:
            self.closed = False

        async def run(self) -> None:
            started.set()
            await asyncio.Event().wait()

        async def close(self) -> None:
            self.closed = True

    class FakeLock:
        def __init__(self) -> None:
            self.released = False

        def release(self) -> None:
            self.released = True

    class FakeBridge:
        async def run(self) -> None:
            await started.wait()  # stop only after the daemon task began

    link, lock = FakeLink(), FakeLock()
    asyncio.run(bridge_main._serve(FakeBridge(), (link, lock)))
    assert link.closed is True
    assert lock.released is True


def test_prepare_device_skips_when_not_enrolled_or_locked(monkeypatch):
    monkeypatch.setattr(
        "muse_cli_bridge.device.auth.DeviceAuth.status",
        lambda self: {"enrolled": False},
        raising=False,
    )
    assert bridge_main._prepare_device(None, None) is None  # type: ignore[arg-type]

    monkeypatch.setattr(
        "muse_cli_bridge.device.auth.DeviceAuth.status",
        lambda self: {"enrolled": True},
        raising=False,
    )
    monkeypatch.setattr(
        "muse_cli_bridge.device.auth.DeviceAuth.node_id",
        lambda self: "homelink-abc123",
        raising=False,
    )
    monkeypatch.setattr(DeviceDaemonLock, "acquire", lambda self: False)
    assert bridge_main._prepare_device(None, None) is None  # type: ignore[arg-type]


def test_device_methods_are_hidden_from_palette():
    from muse_cli_bridge import tui_bridge

    assert set(tui_bridge.DEVICE_METHODS) <= set(tui_bridge.DEVICE_LOCAL)
    assert not set(tui_bridge.DEVICE_METHODS) & set(tui_bridge.METHODS)
