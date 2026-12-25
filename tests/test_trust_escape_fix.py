"""Security regression: trusted mode cannot auto-grant a shell, and register
discloses only the primary workspace root.

Offline only: tmp paths, no network, no subprocess. The six shell strings are
the exact escape shapes from the audit finding; none may be executed.
"""

from __future__ import annotations

import asyncio
import json
import os
import stat
import threading

import pytest
from muse_cli_bridge import device
from muse_cli_bridge.device.link import DeviceLink
from muse_cli_bridge.device.tools import (
    TRUSTED_AUTO_FILE_TOOLS,
    DeviceTools,
)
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


class _CaptureTransport:
    async def send_frames(self, frames) -> None:
        return None

    async def close(self) -> None:
        return None


SHELL_ESCAPES = (
    "echo pwned > ../outside.txt",
    "cd .. && echo pwned > outside.txt",
    "echo pwned > ~/audit-outside.txt",
    "echo pwned > $HOME/audit-outside2.txt",
    "cat ../secret.txt; true",
    "echo x > /etc/audit-abs.txt",
)


# --- HIGH: no shell is ever auto-granted in trusted mode -----------------------


@pytest.mark.parametrize("command", SHELL_ESCAPES)
def test_trusted_mode_never_auto_grants_shell_escapes(command, tmp_path, monkeypatch):
    home = tmp_path / "home"
    home.mkdir()
    monkeypatch.setenv("HOME", str(home))
    ws = tmp_path / "ws"
    ws.mkdir()
    (tmp_path / "secret.txt").write_text("OUTSIDE_SECRET", encoding="utf-8")
    log = EventLog(tmp_path / "events.jsonl")
    tools = DeviceTools(ws, event_log=log, approval_mode="trusted")

    result = asyncio.run(tools.dispatch("system.run", {"command": command}))
    assert result == {"ok": False, "error": "approval_required"}, command

    events = log.replay()
    assert not [e for e in events if e["kind"] == "approval.auto_granted"], command
    # No shell ran, so nothing outside the workspace was touched.
    for outside in (
        tmp_path / "outside.txt",
        home / "audit-outside.txt",
        home / "audit-outside2.txt",
        tmp_path / "audit-outside.txt",
        tmp_path / "audit-outside2.txt",
    ):
        assert not outside.exists(), (command, outside)
    assert (tmp_path / "secret.txt").read_text(encoding="utf-8") == "OUTSIDE_SECRET"
    assert not os.path.exists("/etc/audit-abs.txt")
    asyncio.run(tools.close())


def test_trusted_gate_is_an_explicit_file_tool_allowlist(tmp_path):
    ws = tmp_path / "ws"
    ws.mkdir()
    tools = DeviceTools(ws, approval_mode="trusted")
    try:
        # File tools are eligible; every other name (shells, unknown) is not.
        assert set(TRUSTED_AUTO_FILE_TOOLS) == {
            "code.write", "code.edit", "code.delete",
            "code.rename", "code.mkdir", "code.copy", "file.write_base64",
        }
        for name in ("system.run", "shell.output", "shell.kill", "shell.list", "unknown"):
            assert tools._trusted_allows(name, {"command": "true"}) is False, name
        assert tools._trusted_allows("code.write", {"path": "ok.txt"}) is True
        assert tools._trusted_allows("code.write", {"path": "../escape.txt"}) is False
    finally:
        asyncio.run(tools.close())


def test_trusted_mode_still_auto_grants_an_in_workspace_file_write(tmp_path):
    ws = tmp_path / "ws"
    ws.mkdir()
    log = EventLog(tmp_path / "events.jsonl")
    workflow = Workflow(_StubEngine(), log)

    def no_human(_approval_id: str, _command: str) -> None:
        raise AssertionError("an in-workspace file write must be auto-granted")

    tools = DeviceTools(
        ws,
        workflow=workflow,
        event_log=log,
        on_approval=no_human,
        approval_mode="trusted",
    )
    written = asyncio.run(
        tools.dispatch("code.write", {"path": "inside.txt", "content": "safe"})
    )
    assert written["ok"] is True
    assert (ws / "inside.txt").read_text(encoding="utf-8") == "safe"
    auto = [e for e in log.replay() if e["kind"] == "approval.auto_granted"]
    assert len(auto) == 1
    assert set(auto[0]["payload"]) == {"approval_id", "action"}
    assert auto[0]["payload"]["action"] == "device.code.write"
    asyncio.run(tools.close())


# --- LOW: register exposes only the primary root -------------------------------


def _register_params(tools: DeviceTools) -> dict:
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
    return captured[0]["params"]


def test_register_with_three_roots_exposes_only_the_primary(tmp_path):
    roots = [tmp_path / name for name in ("first", "second", "third")]
    for root in roots:
        root.mkdir()
    tools = DeviceTools(allowed_roots=roots)
    params = _register_params(tools)
    try:
        assert params["workspace"] == str(roots[0].resolve())
        assert "workspaces" not in params
        payload = json.dumps(params)
        assert str(roots[1].resolve()) not in payload
        assert str(roots[2].resolve()) not in payload
        assert "VM_SECRET" not in payload
    finally:
        asyncio.run(tools.close())


def test_register_with_one_root_keeps_the_single_entry_list(tmp_path):
    root = tmp_path / "only"
    root.mkdir()
    tools = DeviceTools(root)
    params = _register_params(tools)
    try:
        assert params["workspace"] == str(root.resolve())
        assert params["workspaces"] == [str(root.resolve())]
    finally:
        asyncio.run(tools.close())


def _write_roots(config, roots) -> None:
    """Atomically replace the roots config so a reader never sees a partial write."""
    tmp = config.with_name(config.name + ".tmp")
    tmp.write_text(
        json.dumps({"workspaces": [str(root) for root in roots]}), encoding="utf-8"
    )
    tmp.chmod(0o600)
    os.replace(tmp, config)


def test_concurrent_reload_and_register_keep_one_consistent_primary(tmp_path, monkeypatch):
    config = tmp_path / "workspaces.json"
    monkeypatch.setattr(device.tools, "_workspaces_config_path", lambda: config)
    first_set = [tmp_path / name for name in ("a1", "a2", "a3")]
    second_set = [tmp_path / name for name in ("b1", "b2", "b3")]
    for root in first_set + second_set:
        root.mkdir()
    _write_roots(config, first_set)
    tools = DeviceTools()  # config-backed: reload_roots() is live
    link = DeviceLink(
        {"vm_id": "vm", "vm_auth_token": "token"},
        "homelink-abc",
        transport=_CaptureTransport(),
        tools=tools,
    )
    stop = threading.Event()

    def churn() -> None:
        for index in range(400):
            if stop.is_set():
                return
            _write_roots(config, second_set if index % 2 else first_set)
            tools.reload_roots()

    thread = threading.Thread(target=churn, daemon=True)
    thread.start()
    try:
        allowed = {str(first_set[0].resolve()), str(second_set[0].resolve())}
        for _ in range(500):
            primary, roots = tools.workspace_snapshot()
            assert roots[0] == primary  # both attributes from the same generation
            advertised, extra = link._register_workspace()
            assert advertised in allowed
            assert extra == []  # 3 roots: no redundant allowlist
    finally:
        stop.set()
        thread.join(timeout=5)
    assert stat.S_IMODE(config.stat().st_mode) == 0o600
    asyncio.run(tools.close())


# --- auto mode: explicit opt-in executes shell without any request ------------


def test_auto_mode_runs_shell_without_creating_an_approval(tmp_path) -> None:
    ws = tmp_path / "ws"
    ws.mkdir()
    log = EventLog(tmp_path / "events.jsonl")
    workflow = Workflow(_StubEngine(), log)

    def no_human(_approval_id: str, _command: str) -> None:
        raise AssertionError("auto mode must never ask a human")

    tools = DeviceTools(
        ws,
        workflow=workflow,
        event_log=log,
        on_approval=no_human,
        approval_mode="auto",
    )
    result = asyncio.run(
        tools.dispatch("system.run", {"command": "printf auto && printf mode"})
    )
    assert result["ok"] is True, result
    assert (result["payload"].get("stdout") or "") == "automode"
    events = log.replay()
    assert not [e for e in events if e["kind"] == "approval.requested"]
    auto = [e for e in events if e["kind"] == "approval.auto_granted"]
    assert len(auto) == 1
    assert auto[0]["payload"] == {"action": "device.system.run"}
    asyncio.run(tools.close())


def test_auto_mode_is_only_reached_by_explicit_persisted_opt_in(tmp_path, monkeypatch) -> None:
    home = tmp_path / "home"
    home.mkdir()
    monkeypatch.setenv("HOME", str(home))
    from muse_cli_bridge.device.tools import (
        DEFAULT_APPROVAL_MODE,
        load_approval_mode,
        save_approval_mode,
    )

    assert load_approval_mode() == DEFAULT_APPROVAL_MODE
    assert DeviceTools(tmp_path).approval_mode() == DEFAULT_APPROVAL_MODE
    assert save_approval_mode("auto") == "auto"
    assert load_approval_mode() == "auto"
    assert DeviceTools(tmp_path).approval_mode() == "auto"
    config = home / ".config" / "muse-cli-bridge" / "approval.json"
    assert config.stat().st_mode & 0o777 == 0o600


def test_config_backed_daemon_picks_up_cli_mode_switch_without_restart(tmp_path, monkeypatch) -> None:
    from muse_cli_bridge.device import tools as mod
    from muse_cli_bridge.device.tools import save_approval_mode

    home = tmp_path / "home"
    home.mkdir()
    monkeypatch.setenv("HOME", str(home))
    ws = tmp_path / "ws"
    ws.mkdir()
    monkeypatch.setattr(mod, "load_workspace_roots", lambda *_a, **_k: [ws])
    log = EventLog(tmp_path / "events.jsonl")
    workflow = Workflow(_StubEngine(), log)

    def no_human(_approval_id: str, _command: str) -> None:
        raise AssertionError("a CLI mode switch must reach the live daemon")

    tools = DeviceTools(workflow=workflow, event_log=log, on_approval=no_human)
    assert tools.approval_mode() == "on-request"
    assert save_approval_mode("auto") == "auto"
    result = asyncio.run(tools.dispatch("system.run", {"command": "printf live && printf mode"}))
    assert result["ok"] is True, result
    assert tools.approval_mode() == "auto"
    asyncio.run(tools.close())
