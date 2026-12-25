"""Agent 15: offline config/permission edge cases (fail-closed boundaries)."""

from __future__ import annotations

import asyncio
import json
import time

import pytest
from muse_cli_bridge.device import autostart
from muse_cli_bridge.device import tools as device_tools
from muse_cli_bridge.device.dedupe import DedupeJournal
from muse_cli_bridge.device.framing import (
    ControlMessageDecoder,
    decode_service,
    decode_service_frame,
    decode_transport_frame,
)
from muse_cli_bridge.device.link import DeviceLink
from muse_cli_bridge.device.lock import DeviceDaemonLock
from muse_cli_bridge.device.tools import (
    MAX_APPROVAL_CONFIG_BYTES,
    MAX_PATH_CHARS,
    ToolError,
    load_approval_mode,
    load_workspace_roots,
)
from muse_cli_bridge.models import ChatRequest, Chunk, Health
from muse_cli_bridge.tui_bridge import APPROVAL_MODE_INVALID, TuiBridge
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


class CountingTools:
    def __init__(self) -> None:
        self.calls: list[tuple[str | None, str, dict]] = []

    async def dispatch(self, command, params, *, invoke_id=None):
        self.calls.append((invoke_id, command, params))
        return {"ok": True, "payload": {"done": True}}

    async def close(self) -> None:
        return None


async def until(predicate, timeout_s: float = 2.0) -> None:
    deadline = time.monotonic() + timeout_s
    while time.monotonic() < deadline:
        if predicate():
            return
        await asyncio.sleep(0.002)
    pytest.fail("condition not met in time")


# --- approval mode config -----------------------------------------------------


def test_auto_mode_config_with_loose_permissions_fails_closed(tmp_path, monkeypatch):
    config = tmp_path / "approval.json"
    monkeypatch.setattr(device_tools, "_approval_config_path", lambda: config)
    config.write_text('{"mode":"auto"}', encoding="utf-8")

    config.chmod(0o644)
    assert load_approval_mode() == "on-request"
    config.chmod(0o600)
    assert load_approval_mode() == "auto"


def test_auto_mode_config_symlink_and_oversize_fail_closed(tmp_path, monkeypatch):
    config = tmp_path / "approval.json"
    monkeypatch.setattr(device_tools, "_approval_config_path", lambda: config)
    real = tmp_path / "real.json"
    real.write_text('{"mode":"auto"}', encoding="utf-8")
    config.symlink_to(real)
    assert load_approval_mode() == "on-request"

    config.unlink()
    config.write_text(
        '{"mode":"auto","pad":"' + "x" * MAX_APPROVAL_CONFIG_BYTES + '"}',
        encoding="utf-8",
    )
    assert load_approval_mode() == "on-request"


def test_bridge_approval_mode_write_failure_is_a_fixed_error(tmp_path, monkeypatch):
    config = tmp_path / "approval.json"
    monkeypatch.setattr(device_tools, "_approval_config_path", lambda: config)
    ws = tmp_path / "ws"
    ws.mkdir()
    tools = device_tools.DeviceTools(ws)
    bridge = TuiBridge(cli_runner=object(), gateway_methods=frozenset(), device_tools=tools)
    monkeypatch.setattr(
        device_tools,
        "save_approval_mode",
        lambda _mode: (_ for _ in ()).throw(OSError("disk full /secret/path")),
    )

    result = asyncio.run(
        bridge.handle({"id": 1, "method": "device.mode", "params": {"mode": "auto"}})
    )
    assert result["error"] == APPROVAL_MODE_INVALID
    assert "secret" not in json.dumps(result)
    assert tools.approval_mode() == "on-request"
    asyncio.run(tools.close())


# --- workspace config ---------------------------------------------------------


def test_workspace_config_permission_and_content_failures(tmp_path, monkeypatch):
    ws = tmp_path / "ws"
    ws.mkdir()
    config = tmp_path / "workspaces.json"
    monkeypatch.setattr(device_tools, "_workspaces_config_path", lambda: config)
    config.write_text(json.dumps({"workspaces": [str(ws)]}), encoding="utf-8")

    config.chmod(0o644)
    with pytest.raises(ToolError) as exc:
        load_workspace_roots()
    assert exc.value.code == "insecure_workspace_config"

    config.chmod(0o600)
    assert load_workspace_roots() == (ws.resolve(),)

    for payload in (
        "not json",
        json.dumps({"workspaces": []}),
        json.dumps({"workspaces": ["bad\npath"]}),
        json.dumps({"workspaces": ["x" * (MAX_PATH_CHARS + 1)]}),
    ):
        config.write_text(payload, encoding="utf-8")
        with pytest.raises(ToolError) as exc:
            load_workspace_roots()
        assert exc.value.code == "invalid_workspace_config"


# --- dedupe journal -----------------------------------------------------------


def test_dedupe_journal_ignores_malformed_records_and_keeps_unicode_ids(tmp_path):
    path = tmp_path / "dedupe.json"
    path.write_text("{not json", encoding="utf-8")
    assert not DedupeJournal(path).seen("inv-1")
    path.write_text("[1, 2, 3]", encoding="utf-8")
    assert not DedupeJournal(path).seen("inv-1")

    path.write_text(
        json.dumps(
            {"ids": ["inv-ü-🚀", "", 42, "x" * 257]},
            ensure_ascii=False,
        ),
        encoding="utf-8",
    )
    journal = DedupeJournal(path)
    assert journal.seen("inv-ü-🚀") is True
    assert journal.seen("") is False
    assert journal.seen(42) is False
    assert journal.seen("x" * 257) is False


def test_journal_write_failure_is_fail_soft_during_mutating_invoke(tmp_path):
    class FailingJournal(DedupeJournal):
        def _persist(self) -> None:
            raise OSError("permission denied /secret/path")

    async def scenario() -> None:
        transport = FakeResultTransport()
        link = DeviceLink(
            {"vm_id": "vm-test", "vm_auth_token": "NOT_A_REAL_TOKEN"},
            "homelink-test",
            transport=transport,
            tools=CountingTools(),
            journal=FailingJournal(tmp_path / "dedupe.json"),
        )
        link._registered.set()
        link._dispatch_invoke(
            {
                "id": "inv-journal-fail",
                "method": "link.invoke",
                "command": "code.write",
                "params": {"path": "a.txt", "content": "x"},
            }
        )
        await until(lambda: bool(link._completed))
        assert link._completed["inv-journal-fail"]["ok"] is True
        assert len(link.tools.calls) == 1
        assert results(transport)[0]["ok"] is True

    asyncio.run(scenario())


class FakeResultTransport:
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


def results(transport: FakeResultTransport) -> list[dict]:
    decoder = ControlMessageDecoder()
    out: list[dict] = []
    for frame in transport.sent:
        _ident, _index, _count, record = decode_transport_frame(frame)
        _service, service_frame = decode_service(record)
        out.extend(decoder.feed(decode_service_frame(service_frame)["body"]))
    return [item for item in out if item.get("method") == "link.result"]


# --- autostart / lock / inbox -------------------------------------------------


def test_autostart_install_write_failure_is_a_fixed_code(tmp_path, monkeypatch):
    blocker = tmp_path / "blocker"
    blocker.write_text("not a directory", encoding="utf-8")
    monkeypatch.setattr(autostart, "unit_path", lambda: blocker / "unit")
    with pytest.raises(autostart.AutostartError) as exc:
        autostart.install(executable="/usr/bin/true", roots=[str(tmp_path)])
    assert exc.value.code == "unit_write_failed"


def test_autostart_remove_failure_is_a_fixed_code(tmp_path, monkeypatch):
    unit = tmp_path / "unit"
    unit.write_text("unit", encoding="utf-8")
    monkeypatch.setattr(autostart, "unit_path", lambda: unit)
    monkeypatch.setattr(autostart, "wanted_path", lambda: tmp_path / "missing")

    def fail(self):  # noqa: ANN001 - patched Path.unlink
        raise OSError("permission denied /secret/path")

    monkeypatch.setattr(autostart.Path, "unlink", fail)
    with pytest.raises(autostart.AutostartError) as exc:
        autostart.remove()
    assert exc.value.code == "unit_remove_failed"


def test_device_lock_fails_soft_when_parent_is_not_a_directory(tmp_path):
    blocker = tmp_path / "blocker"
    blocker.write_text("not a directory", encoding="utf-8")
    path = blocker / "device-daemon.lock"
    lock = DeviceDaemonLock(path, node_id="homelink-test")
    assert lock.acquire() is False
    assert lock._fd is None
    assert DeviceDaemonLock.running(path) is False


def test_unreadable_approval_inbox_degrades_to_empty(tmp_path):
    inbox = tmp_path / "approvals.json"
    inbox.mkdir()  # a directory cannot be read as JSON
    workflow = Workflow(
        StubEngine(),
        EventLog(tmp_path / "events.jsonl"),
        approval_path=inbox,
    )
    assert workflow.pending_approvals() == []
    assert workflow.approval_status("apr-1") == "unknown"
    assert workflow.approval_fingerprint("apr-1") == ""


def test_save_approval_mode_translates_os_error_to_fixed_code(tmp_path, monkeypatch) -> None:
    config = tmp_path / "approval.json"
    monkeypatch.setattr(device_tools, "_approval_config_path", lambda: config)

    def fail(*_a: object, **_k: object) -> None:
        raise OSError("disk full /home/secret/path")

    monkeypatch.setattr(device_tools, "_write_private_json", fail)
    with pytest.raises(ToolError) as exc:
        device_tools.save_approval_mode("auto")
    assert exc.value.code == "state_write_failed"
    assert "/home/secret/path" not in str(exc.value)
