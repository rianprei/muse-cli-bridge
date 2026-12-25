"""Wave 3: one workspace for shell + code tools, register advertisement and
explicit opt-in approval modes.

Everything is offline: tmp paths, fake workflows and a local config path only.
"""

from __future__ import annotations

import asyncio
import json
import stat

import pytest
from muse_cli_bridge import device
from muse_cli_bridge.device.link import DeviceLink
from muse_cli_bridge.device.tools import (
    DEFAULT_APPROVAL_MODE,
    DeviceTools,
    ToolError,
    load_approval_mode,
    save_approval_mode,
)
from muse_cli_bridge.models import ChatRequest, Chunk, Health
from muse_cli_bridge.tui_bridge import APPROVAL_MODE_INVALID, TuiBridge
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


class _CaptureTransport:
    async def send_frames(self, frames) -> None:
        return None

    async def close(self) -> None:
        return None


# --- 1. unified cwd -----------------------------------------------------------


def test_system_run_defaults_to_workspace_and_code_read_agrees(tmp_path, monkeypatch):
    ws = tmp_path / "ws"
    ws.mkdir()
    (ws / "marker.txt").write_text("SHARED_WORKSPACE\n", encoding="utf-8")
    # The daemon may be started from a completely different directory.
    monkeypatch.chdir(tmp_path)
    tools = DeviceTools(ws)

    shell = asyncio.run(tools.dispatch("system.run", {"command": "pwd"}))
    assert shell["ok"] is True
    assert shell["payload"]["stdout"].strip() == str(ws.resolve())

    read = asyncio.run(tools.dispatch("code.read", {"path": "marker.txt"}))
    assert read["ok"] is True
    assert "SHARED_WORKSPACE" in read["payload"]["content"]
    assert read["payload"]["path"] == "marker.txt"
    asyncio.run(tools.close())


def test_relative_cwd_resolves_against_primary_root_not_a_secondary(tmp_path):
    primary = tmp_path / "primary"
    secondary = tmp_path / "secondary"
    for root, label in ((primary, "PRIMARY"), (secondary, "SECONDARY")):
        (root / "sub").mkdir(parents=True)
        (root / "sub" / "marker.txt").write_text(label, encoding="utf-8")
    tools = DeviceTools(allowed_roots=[primary, secondary])

    # 'cat <relative>' is an auto-allowed read form, so no approval is needed.
    result = asyncio.run(
        tools.dispatch(
            "system.run", {"command": "cat marker.txt", "cwd": "sub"}
        )
    )
    assert result["ok"] is True
    assert result["payload"]["stdout"].strip() == "PRIMARY"
    asyncio.run(tools.close())


def test_approval_detail_shows_resolved_cwd(tmp_path):
    ws = tmp_path / "ws"
    ws.mkdir()
    workflow = Workflow(_StubEngine(), EventLog(tmp_path / "events.jsonl"))
    seen: list[str] = []

    async def approver(approval_id: str, _command: str) -> None:
        seen.extend(row["detail"] for row in workflow.pending_approvals())
        await workflow.approve(approval_id, "yes")

    tools = DeviceTools(ws, workflow=workflow, on_approval=approver)
    result = asyncio.run(
        tools.dispatch("system.run", {"command": "printf NEEDS_SHELL", "cwd": "."})
    )
    assert result["ok"] is True
    assert any(
        f"shell command in {ws.resolve()}:" in detail and "NEEDS_SHELL" in detail
        for detail in seen
    ), seen
    assert not any("shell command in .:" in detail for detail in seen)
    asyncio.run(tools.close())


# --- 2. register advertisement -----------------------------------------------


def test_register_payload_advertises_workspace_without_secrets(tmp_path):
    primary = tmp_path / "primary"
    secondary = tmp_path / "secondary"
    primary.mkdir()
    secondary.mkdir()
    tools = DeviceTools(allowed_roots=[primary, secondary])
    link = DeviceLink(
        {"vm_id": "vm", "vm_auth_token": "VM_SECRET"},
        "homelink-abc",
        transport=_CaptureTransport(),
        tools=tools,
    )
    captured: list[dict] = []

    async def capture(message: dict) -> None:
        captured.append(message)

    link._send_control = capture  # type: ignore[method-assign]
    asyncio.run(link._open_control())
    params = captured[0]["params"]
    assert captured[0]["method"] == "link.register"
    assert params["workspace"] == str(primary.resolve())
    # A multi-root allowlist is private: no redundant `workspaces` field.
    assert "workspaces" not in params
    assert str(secondary.resolve()) not in json.dumps(params)
    assert "VM_SECRET" not in json.dumps(params)
    asyncio.run(tools.close())


def test_register_workspace_falls_back_without_a_real_tools_object():
    class StubTools:
        pass

    link = DeviceLink(
        {"vm_id": "vm", "vm_auth_token": "token"},
        "homelink-abc",
        transport=_CaptureTransport(),
        tools=StubTools(),  # type: ignore[arg-type]
    )
    assert link._register_workspace() == ("", [])


# --- 3. approval modes --------------------------------------------------------


def test_approval_mode_config_is_0600_and_fails_closed(tmp_path, monkeypatch):
    config = tmp_path / "approval.json"
    monkeypatch.setattr(device.tools, "_approval_config_path", lambda: config)

    assert load_approval_mode() == "on-request"
    assert save_approval_mode("trusted") == "trusted"
    assert json.loads(config.read_text(encoding="utf-8")) == {"mode": "trusted"}
    assert stat.S_IMODE(config.stat().st_mode) == 0o600
    assert load_approval_mode() == "trusted"
    # A fresh instance picks up the persisted opt-in.
    assert DeviceTools(tmp_path).approval_mode() == "trusted"

    for mode in ("bogus", "", None, 42):
        with pytest.raises(ToolError) as exc:
            save_approval_mode(mode)
        assert exc.value.code == "invalid_approval_mode"

    # Loose permissions and malformed content must never enable trusted.
    config.chmod(0o644)
    assert load_approval_mode() == "on-request"
    config.chmod(0o600)
    config.write_text('{"mode": "bogus"}', encoding="utf-8")
    assert load_approval_mode() == "on-request"
    config.write_text("not json", encoding="utf-8")
    assert load_approval_mode() == "on-request"


def test_trusted_mode_auto_grants_only_in_workspace_and_audits_minimally(
    tmp_path, monkeypatch
):
    config = tmp_path / "approval.json"
    monkeypatch.setattr(device.tools, "_approval_config_path", lambda: config)
    ws = tmp_path / "ws"
    ws.mkdir()
    outside = tmp_path / "outside.txt"
    log = EventLog(tmp_path / "events.jsonl")
    workflow = Workflow(_StubEngine(), log)

    def no_human(_approval_id: str, _command: str) -> None:
        raise AssertionError("trusted mode must not ask the human for in-workspace calls")

    tools = DeviceTools(ws, workflow=workflow, event_log=log, on_approval=no_human)
    assert tools.approval_mode() == DEFAULT_APPROVAL_MODE
    assert tools.set_approval_mode("trusted") == "trusted"

    secret = "SECRET_TRUSTED_CONTENT"
    written = asyncio.run(
        tools.dispatch("code.write", {"path": "note.txt", "content": secret})
    )
    assert written["ok"] is True
    assert (ws / "note.txt").read_text(encoding="utf-8") == secret
    assert not outside.exists()  # untouched by the trusted grant

    events = log.replay()
    auto = [event for event in events if event["kind"] == "approval.auto_granted"]
    assert len(auto) == 1
    assert set(auto[0]["payload"]) == {"approval_id", "action"}
    assert auto[0]["payload"]["action"] == "device.code.write"
    assert secret not in json.dumps(events)
    # The human callback never fired, but the fingerprint gate still ran.
    assert any(event["kind"] == "device.approval_granted" for event in events)
    asyncio.run(tools.close())


def test_trusted_mode_outside_path_can_still_be_approved_by_a_human(tmp_path, monkeypatch):
    config = tmp_path / "approval.json"
    monkeypatch.setattr(device.tools, "_approval_config_path", lambda: config)
    ws = tmp_path / "ws"
    ws.mkdir()
    outside = tmp_path / "outside.txt"
    workflow = Workflow(_StubEngine(), EventLog(tmp_path / "events.jsonl"))

    # With nobody to approve, an outside path stays blocked even in trusted
    # mode: the trusted gate only covers in-workspace paths.
    strict = DeviceTools(ws)
    strict.set_approval_mode("trusted")
    blocked = asyncio.run(
        strict.dispatch("code.write", {"path": str(outside), "content": "blocked"})
    )
    assert blocked == {"ok": False, "error": "approval_required"}
    assert not outside.exists()
    asyncio.run(strict.close())

    asked: list[str] = []
    tools = DeviceTools(
        ws,
        workflow=workflow,
        on_approval=lambda ident, cmd: (asked.append(cmd), tools.approve(ident, "yes"))[1],
        approval_wait_s=1,
    )
    tools.set_approval_mode("trusted")
    result = asyncio.run(
        tools.dispatch("code.write", {"path": str(outside), "content": "ok"})
    )
    # A human was asked, but containment still refuses the write itself.
    assert result == {"ok": False, "error": "path_outside_workspace"}
    assert not outside.exists()
    assert asked == ["code.write"]
    shell = asyncio.run(
        tools.dispatch(
            "system.run", {"command": "printf hi; true", "cwd": str(tmp_path)}
        )
    )
    # The human had to approve, and containment still refuses the execution.
    assert shell == {"ok": False, "error": "path_outside_workspace"}
    assert asked[-1] == "system.run"  # outside cwd also needed a human
    asyncio.run(tools.close())


def test_bridge_device_mode_get_set_and_fixed_errors(tmp_path, monkeypatch):
    config = tmp_path / "approval.json"
    monkeypatch.setattr(device.tools, "_approval_config_path", lambda: config)
    ws = tmp_path / "ws"
    ws.mkdir()
    tools = DeviceTools(ws)
    bridge = TuiBridge(cli_runner=object(), gateway_methods=frozenset(), device_tools=tools)

    def call(method: str, params: dict | None = None) -> dict:
        return asyncio.run(
            bridge.handle({"id": 1, "method": method, "params": params or {}})
        )

    assert call("device.mode")["result"] == {"mode": "on-request"}
    assert call("device.mode", {"mode": "trusted"})["result"] == {"mode": "trusted"}
    assert tools.approval_mode() == "trusted"
    assert load_approval_mode() == "trusted"
    assert call("device.mode", {"mode": "bogus"})["error"] == APPROVAL_MODE_INVALID
    assert tools.approval_mode() == "trusted"
    assert call("device.mode")["result"] == {"mode": "trusted"}
    assert call("device.mode", {"mode": "on-request"})["result"] == {"mode": "on-request"}
    asyncio.run(tools.close())


def test_bridge_device_mode_without_tools_reports_default():
    bridge = TuiBridge(cli_runner=object(), gateway_methods=frozenset())
    result = asyncio.run(
        bridge.handle({"id": 1, "method": "device.mode", "params": {}})
    )
    assert result["result"] == {"mode": "on-request"}


@pytest.fixture(autouse=True)
def _isolated_approval_home(tmp_path, monkeypatch):
    """These tests assume the default on-request posture, not the operator's."""
    home = tmp_path / "home"
    home.mkdir(exist_ok=True)
    monkeypatch.setenv("HOME", str(home))
