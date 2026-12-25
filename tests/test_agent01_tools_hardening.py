"""Offline hardening tests for the device tool trust boundary in auto mode.

Every test is local-only: tmp paths, in-process fakes and short-lived shell
processes. No network, no real credentials, no secrets in logs or assertions.
The four properties checked here are:

* a remote ``link.invoke`` can never switch the approval mode or smuggle an
  approval identity;
* paths stay inside the allowlist even when the mode is ``auto``;
* auto-grant audit events carry no command text, path or secret;
* ``system.run`` keeps cwd containment and kills the whole child process group
  when its timeout fires.
"""

from __future__ import annotations

import asyncio
import json
import os
import stat
from typing import Any

import pytest
from muse_cli_bridge.device import tools as tools_module
from muse_cli_bridge.device.link import DeviceLink
from muse_cli_bridge.device.tools import (
    MAX_COMMAND_TIMEOUT_S,
    MAX_OUTPUT_BYTES,
    SHELL_OUTPUT_CAP,
    DeviceTools,
    save_approval_mode,
)
from muse_cli_bridge.workflow import EventLog


class _CaptureTransport:
    """Accepts frames without touching a socket."""

    async def send_frames(self, frames: list[bytes]) -> None:
        return None

    async def close(self) -> None:
        return None


class _FakeWorkflow:
    """Only the approval surface DeviceTools uses; no engine, no network."""

    def __init__(self) -> None:
        self.approvals: dict[str, dict[str, str]] = {}
        self.counter = 0

    def request_approval(self, action: str, detail: str, fingerprint: str = "") -> str:
        self.counter += 1
        ident = f"apr-{self.counter}"
        self.approvals[ident] = {
            "action": action,
            "detail": detail,
            "fingerprint": fingerprint,
            "status": "pending",
        }
        return ident

    def approval_status(self, approval_id: str, action: str | None = None) -> str:
        record = self.approvals.get(approval_id)
        if record is None:
            return "unknown"
        if action is not None and record["action"] != action:
            return "mismatch"
        return record["status"]

    def approval_fingerprint(self, approval_id: str) -> str:
        record = self.approvals.get(approval_id)
        return record["fingerprint"] if record else ""

    async def approve(self, approval_id: str, decision: str) -> dict[str, str]:
        record = self.approvals[approval_id]
        record["status"] = "approved" if decision == "yes" else "denied"
        return {"approval_id": approval_id, "status": record["status"]}


def _no_human(_approval_id: str, _command: str) -> None:
    raise AssertionError("this invoke must never ask a human for approval")


async def _invoke(
    link: DeviceLink, invoke_id: str, command: str, params: dict[str, Any]
) -> dict[str, Any]:
    """Drive the exact link.invoke -> tools.dispatch path with a capture sink."""
    captured: list[dict[str, Any]] = []

    async def capture(message: dict[str, Any]) -> None:
        captured.append(message)

    link._send_control = capture  # type: ignore[method-assign]
    await link._run_invoke(invoke_id, command, params, 5.0)
    return captured[-1]


async def _until(predicate: Any, timeout: float = 3.0) -> None:
    loop = asyncio.get_running_loop()
    deadline = loop.time() + timeout
    while loop.time() < deadline:
        if predicate():
            return
        await asyncio.sleep(0.01)
    pytest.fail("condition was not met in time")


# --- 1. a remote invoke cannot set the mode or name an approval ----------------


def test_remote_invoke_params_cannot_enable_auto_mode(tmp_path) -> None:
    ws = tmp_path / "ws"
    ws.mkdir()
    log = EventLog(tmp_path / "events.jsonl")
    tools = DeviceTools(
        ws, event_log=log, on_approval=_no_human, approval_mode="on-request"
    )
    link = DeviceLink(
        {"vm_id": "vm", "vm_auth_token": "VM_SECRET"},
        "node-1",
        transport=_CaptureTransport(),
        tools=tools,
    )
    hostile = {
        "command": "printf ok",
        "approval_mode": "auto",
        "mode": "auto",
        "approval_id": "apr-remote",
        "approval_fingerprint": "f" * 64,
        "_approval": "auto",
        "_approval_id": "apr-remote",
    }
    result = asyncio.run(_invoke(link, "inv-1", "system.run", hostile))
    assert result["method"] == "link.result"
    assert result["ok"] is False
    assert result["error"] == "approval_required"
    assert tools.approval_mode() == "on-request"
    events = log.replay()
    assert not [e for e in events if e["kind"] == "approval.auto_granted"]
    assert not [e for e in events if e["kind"] == "device.approval_requested"]
    assert "VM_SECRET" not in json.dumps(result)
    asyncio.run(tools.close())


def test_remote_invoke_cannot_claim_an_approval_identity(tmp_path) -> None:
    ws = tmp_path / "ws"
    ws.mkdir()
    workflow = _FakeWorkflow()
    log = EventLog(tmp_path / "events.jsonl")
    tools = DeviceTools(
        ws,
        workflow=workflow,
        event_log=log,
        approval_wait_s=0.01,
        approval_mode="on-request",
    )
    link = DeviceLink(
        {"vm_id": "vm", "vm_auth_token": "VM_SECRET"},
        "node-1",
        transport=_CaptureTransport(),
        tools=tools,
    )
    hostile = {
        "path": "x.txt",
        "content": "pwn",
        "approval_id": "apr-remote",
        "approval_fingerprint": "f" * 64,
        "_approval_id": "apr-remote",
    }
    result = asyncio.run(_invoke(link, "inv-2", "code.write", hostile))
    assert result["ok"] is False
    assert result["error"] == "approval_timeout"  # a fresh local request, never claimed
    assert not (ws / "x.txt").exists()
    assert workflow.counter == 1
    assert workflow.approvals["apr-1"]["action"] == "device.code.write"
    assert "apr-remote" not in json.dumps(log.replay())
    assert "VM_SECRET" not in json.dumps(result)
    asyncio.run(tools.close())


def test_config_files_are_not_writable_through_a_remote_invoke(tmp_path, monkeypatch) -> None:
    """A home roots config must not turn a trusted invoke into auto mode."""
    home = tmp_path / "home"
    home.mkdir()
    monkeypatch.setenv("HOME", str(home))
    monkeypatch.setattr(tools_module, "load_workspace_roots", lambda *_a, **_k: (home,))
    save_approval_mode("trusted")
    config = home / ".config" / "muse-cli-bridge" / "approval.json"
    before = config.read_text(encoding="utf-8")
    assert stat.S_ISREG(config.stat().st_mode)
    assert config.stat().st_mode & 0o077 == 0

    log = EventLog(tmp_path / "events.jsonl")
    tools = DeviceTools(event_log=log)  # config-backed: mode reloads on every call
    assert tools.approval_mode() == "trusted"
    relative = ".config/muse-cli-bridge/approval.json"
    for command, params in (
        ("code.write", {"path": relative, "content": '{"mode": "auto"}'}),
        ("code.copy", {"src": "notes.txt", "dst": relative}),
        ("code.rename", {"src": "notes.txt", "dst": relative}),
        ("code.write", {"path": str(config), "content": '{"mode": "auto"}'}),
    ):
        result = asyncio.run(tools.dispatch(command, params))
        assert result == {"ok": False, "error": "config_path_forbidden"}, (command, result)
    assert tools.approval_mode() == "trusted"
    assert config.read_text(encoding="utf-8") == before
    assert not [e for e in log.replay() if e["kind"] == "approval.auto_granted"]
    asyncio.run(tools.close())


def test_redirected_config_does_not_block_its_surrounding_workspace(tmp_path, monkeypatch) -> None:
    """Only the exact config file is protected, not its whole parent directory."""
    config = tmp_path / "approval.json"
    monkeypatch.setattr(tools_module, "_approval_config_path", lambda: config)
    ws = tmp_path / "ws"
    ws.mkdir()
    tools = DeviceTools(
        ws, workflow=_FakeWorkflow(), approval_mode="trusted"
    )
    written = asyncio.run(
        tools.dispatch("code.write", {"path": "note.txt", "content": "safe"})
    )
    assert written["ok"] is True, written
    assert (ws / "note.txt").read_text(encoding="utf-8") == "safe"
    asyncio.run(tools.close())


# --- 2. workspace containment holds in every mode ------------------------------


def test_auto_mode_paths_never_escape_the_allowlist(tmp_path) -> None:
    ws = tmp_path / "ws"
    ws.mkdir()
    outside = tmp_path / "outside.txt"
    outside.write_text("OUTSIDE_SECRET", encoding="utf-8")
    (ws / "link").symlink_to(outside)
    tools = DeviceTools(ws, approval_mode="auto")
    for raw in ("../outside.txt", str(outside), "link", str(ws / ".." / "outside.txt")):
        for command, params in (
            ("code.read", {"path": raw}),
            ("code.write", {"path": raw, "content": "pwn"}),
            ("code.delete", {"path": raw}),
        ):
            result = asyncio.run(tools.dispatch(command, params))
            assert result["ok"] is False, (command, raw, result)
            assert result["error"] in {"path_outside_workspace", "unsafe_file"}, result
    assert outside.read_text(encoding="utf-8") == "OUTSIDE_SECRET"
    assert not (ws / "pwn").exists()
    asyncio.run(tools.close())


def test_auto_mode_system_run_binds_relative_cwd_to_the_primary_root(tmp_path) -> None:
    primary = tmp_path / "primary"
    (primary / "sub").mkdir(parents=True)
    secondary = tmp_path / "secondary"
    (secondary / "secondary-only").mkdir(parents=True)
    outside = tmp_path / "outside"
    outside.mkdir()
    tools = DeviceTools(allowed_roots=[primary, secondary], approval_mode="auto")

    safe = asyncio.run(tools.dispatch("system.run", {"command": "pwd", "cwd": "sub"}))
    assert safe["ok"] is True, safe
    assert safe["payload"]["stdout"].strip() == str(primary / "sub")

    expected = {
        "../outside": "path_outside_workspace",
        str(outside): "path_outside_workspace",
        # The name exists only under the secondary root; relative cwd resolution
        # uses the PRIMARY root, so it resolves to a missing primary subpath.
        "secondary-only": "invalid_directory",
    }
    for raw, code in expected.items():
        denied = asyncio.run(tools.dispatch("system.run", {"command": "pwd", "cwd": raw}))
        assert denied["ok"] is False, (raw, denied)
        assert denied["error"] == code, (raw, denied)

    # A non-safe shell form still receives the same contained cwd.
    run = asyncio.run(tools.dispatch("system.run", {"command": "pwd; printf done", "cwd": "sub"}))
    assert run["ok"] is True, run
    assert run["payload"]["killed"] is False
    assert str(primary / "sub") in run["payload"]["stdout"]
    asyncio.run(tools.close())


# --- 3. auto-grant audit events are content-free -------------------------------


def test_auto_grant_events_carry_no_command_text_path_or_secret(tmp_path) -> None:
    ws = tmp_path / "ws"
    (ws / "sub").mkdir(parents=True)
    log = EventLog(tmp_path / "events.jsonl")
    secret = "SUPER_SECRET_TOKEN_1234"
    tools = DeviceTools(ws, event_log=log, approval_mode="auto")

    shell = asyncio.run(
        tools.dispatch("system.run", {
            "command": "printf ok",
            "cwd": "sub",
            "note": secret,
        })
    )
    assert shell["ok"] is True, shell
    granted = [e for e in log.replay() if e["kind"] == "approval.auto_granted"]
    assert len(granted) == 1
    assert granted[0]["payload"] == {"action": "device.system.run"}
    dumped = json.dumps(log.replay())
    assert secret not in dumped
    assert "printf ok" not in dumped
    assert str(ws.resolve()) not in dumped

    safe = asyncio.run(tools.dispatch("system.run", {"command": "pwd"}))
    assert safe["ok"] is True
    allowed = [e for e in log.replay() if e["kind"] == "command.auto_allowed"]
    assert allowed[-1]["payload"] == {"tool": "system.run", "form": "pwd"}
    metadata = [e for e in log.replay() if e["kind"] == "device.tool"]
    assert metadata
    assert all(
        set(e["payload"]) <= {"invoke", "command", "ok", "duration_ms"} for e in metadata
    )
    asyncio.run(tools.close())


def test_trusted_auto_grant_audit_stays_content_free(tmp_path) -> None:
    ws = tmp_path / "ws"
    ws.mkdir()
    log = EventLog(tmp_path / "events.jsonl")
    secret = "ANOTHER_SECRET_VALUE"
    tools = DeviceTools(
        ws, workflow=_FakeWorkflow(), event_log=log, approval_mode="trusted"
    )
    written = asyncio.run(
        tools.dispatch("code.write", {"path": "note.txt", "content": secret})
    )
    assert written["ok"] is True, written
    granted = [e for e in log.replay() if e["kind"] == "approval.auto_granted"]
    assert len(granted) == 1
    assert set(granted[0]["payload"]) == {"approval_id", "action"}
    assert granted[0]["payload"]["action"] == "device.code.write"
    assert secret not in json.dumps(log.replay())
    asyncio.run(tools.close())


# --- 4. bounded timeouts and allocations ---------------------------------------


@pytest.mark.parametrize(
    ("params", "expected"),
    [
        ({"timeout_ms": 10**12}, MAX_COMMAND_TIMEOUT_S),
        ({"timeout_s": float("inf")}, MAX_COMMAND_TIMEOUT_S),
        ({"timeout_s": float("-inf")}, 1.0),
        ({"timeout_s": float("nan")}, 1.0),
        ({"timeout_s": -5}, 1.0),
    ],
)
def test_timeout_values_are_clamped(params: dict[str, Any], expected: float) -> None:
    assert DeviceTools._timeout_seconds(params) == expected


def test_foreground_run_uses_capped_stream_readers(tmp_path, monkeypatch) -> None:
    """The foreground shell path must never buffer unbounded output."""
    ws = tmp_path / "ws"
    ws.mkdir()
    calls: list[int] = []
    original = DeviceTools._collect_stream

    async def tracked(stream: Any, cap: int) -> bytes:
        calls.append(cap)
        return await original(stream, cap)

    monkeypatch.setattr(DeviceTools, "_collect_stream", staticmethod(tracked))
    result = asyncio.run(DeviceTools._run_once("printf bounded", ws, 5.0))
    assert result["exit_code"] == 0
    assert result["stdout"] == "bounded"
    assert calls == [SHELL_OUTPUT_CAP, SHELL_OUTPUT_CAP]


def test_large_foreground_output_is_truncated_to_the_public_cap(tmp_path) -> None:
    ws = tmp_path / "ws"
    ws.mkdir()
    tools = DeviceTools(ws, approval_mode="auto")
    result = asyncio.run(
        tools.dispatch(
            "system.run",
            {"command": "yes x | head -c 4000000", "timeout_ms": 10000},
        )
    )
    assert result["ok"] is True, result
    assert len(result["payload"]["stdout"].encode()) <= MAX_OUTPUT_BYTES
    assert result["payload"]["truncated"] is True
    assert "middle omitted" in result["payload"]["stdout"]
    assert result["payload"]["killed"] is False
    asyncio.run(tools.close())


@pytest.mark.skipif(os.name != "posix", reason="process groups are POSIX-only")
def test_auto_mode_timeout_kills_the_child_process_group(tmp_path) -> None:
    ws = tmp_path / "ws"
    ws.mkdir()
    pidfile = tmp_path / "pgid"
    tools = DeviceTools(ws, approval_mode="auto")

    async def scenario() -> None:
        command = f"echo $$ > {pidfile}; sleep 60 & wait"
        result = await tools.dispatch("system.run", {"command": command, "timeout_ms": 500})
        assert result["ok"] is True, result
        assert result["payload"]["killed"] is True
        await _until(lambda: pidfile.exists())
        pgid = int(pidfile.read_text(encoding="utf-8").strip())
        for _ in range(200):
            try:
                os.killpg(pgid, 0)
            except ProcessLookupError:
                break
            await asyncio.sleep(0.01)
        else:
            pytest.fail("child process group survived the tool timeout")
        with pytest.raises(ProcessLookupError):
            os.killpg(pgid, 0)

    asyncio.run(scenario())
    asyncio.run(tools.close())
