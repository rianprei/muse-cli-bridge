"""Regressions for the five follow-up review findings (unbounded search,
repo-local git config, live workspace reload, root path and PTY fd lifetime).

Everything is offline and uses tmp paths only; no outbound network is needed.
"""

from __future__ import annotations

import asyncio
import json
import os
import subprocess
from pathlib import Path
from typing import Any

import pytest
from muse_cli_bridge.device import tools as tools_mod
from muse_cli_bridge.device.tools import DeviceTools, ToolError
from muse_cli_bridge.tui_bridge import TuiBridge


class NoRunner:
    async def run(self, *_args: Any, **_kwargs: Any) -> dict:
        raise AssertionError("workspace methods must never delegate to a CLI child")


# --- 1. unbounded regex in code.search ---------------------------------------


def _huge_line_workspace(tmp_path: Path) -> Path:
    ws = tmp_path / "ws"
    ws.mkdir()
    (ws / "huge.txt").write_text("a" * (100 * 1024) + "\n", encoding="utf-8")
    return ws


def test_search_catastrophic_regex_returns_within_deadline(tmp_path):
    ws = _huge_line_workspace(tmp_path)
    tools = DeviceTools(ws)

    async def scenario() -> dict:
        async with asyncio.timeout(3.0):
            return await tools.dispatch("code.search", {"query": r"(a+)+$"})

    result = asyncio.run(scenario())
    assert result["ok"] is True
    assert result["payload"]["count"] >= 0
    asyncio.run(tools.close())


def test_search_fallback_without_rg_uses_bounded_matcher(tmp_path, monkeypatch):
    """When rg is absent, the in-process fallback must still be time-bounded."""
    ws = _huge_line_workspace(tmp_path)
    tools = DeviceTools(ws)

    async def no_rg(*_args: Any, **_kwargs: Any) -> dict:
        raise ToolError("command_unavailable")

    monkeypatch.setattr(DeviceTools, "_run_argv", staticmethod(no_rg))

    async def scenario() -> dict:
        async with asyncio.timeout(3.0):
            return await tools.dispatch("code.search", {"query": r"(a+)+$"})

    result = asyncio.run(scenario())
    assert result["ok"] is True
    asyncio.run(tools.close())


# --- 2. repo-local git config must not reach auto-allowed git forms -----------


def test_git_read_forms_ignore_repo_local_fsmonitor(tmp_path):
    repo = tmp_path / "repo"
    repo.mkdir()
    subprocess.run(["git", "init", "-q", str(repo)], check=True, capture_output=True)
    marker = tmp_path / "fsmonitor-executed"
    subprocess.run(
        ["git", "-C", str(repo), "config", "core.fsmonitor", f"touch {marker}"],
        check=True,
        capture_output=True,
    )
    (repo / "tracked.txt").write_text("content", encoding="utf-8")

    tools = DeviceTools(repo)
    try:
        assert asyncio.run(tools.dispatch("git.status", {}))["ok"] is True
        assert not marker.exists()
        safe_status = asyncio.run(tools.dispatch("system.run", {"command": "git status"}))
        assert safe_status["ok"] is True
        assert not marker.exists()
        assert asyncio.run(tools.dispatch("git.diff", {}))["ok"] is True
        assert not marker.exists()
        safe_diff = asyncio.run(
            tools.dispatch("system.run", {"command": "git diff --stat"})
        )
        assert safe_diff["ok"] is True
        assert not marker.exists()
    finally:
        asyncio.run(tools.close())


# --- 3. workspace edits take effect in the live daemon ------------------------


def test_workspace_removal_revokes_live_daemon(tmp_path, monkeypatch):
    first = tmp_path / "one"
    second = tmp_path / "two"
    first.mkdir()
    second.mkdir()
    (second / "secret.txt").write_text("LIVE_SECRET", encoding="utf-8")
    config = tmp_path / "workspaces.json"
    config.write_text(json.dumps({"workspaces": [str(first), str(second)]}), encoding="utf-8")
    config.chmod(0o600)
    monkeypatch.setattr(tools_mod, "_workspaces_config_path", lambda: config)

    # No explicit roots: this instance is config-backed like the embedded TUI
    # daemon, so its allowlist must follow config edits.
    tools = DeviceTools()
    bridge = TuiBridge(
        cli_runner=NoRunner(), gateway_methods=frozenset(), device_tools=tools
    )
    try:
        before = asyncio.run(
            tools.dispatch("code.read", {"path": str(second / "secret.txt")})
        )
        assert before["ok"] is True
        assert "LIVE_SECRET" in before["payload"]["content"]

        removed = asyncio.run(
            bridge.handle({
                "id": 1,
                "method": "device.workspaces.remove",
                "params": {"path": str(second)},
            })
        )
        assert removed["result"] == {"roots": [str(first)]}
        # The handler itself must have updated the live instance; no dispatch
        # has run yet, so this isolates the immediate-reload wiring.
        assert tools.allowed_roots == (first.resolve(),)

        after = asyncio.run(
            tools.dispatch("code.read", {"path": str(second / "secret.txt")})
        )
        assert after == {"ok": False, "error": "path_outside_workspace"}

        added = asyncio.run(
            bridge.handle({
                "id": 2,
                "method": "device.workspaces.add",
                "params": {"path": str(second)},
            })
        )
        assert added["result"] == {"roots": [str(first), str(second)]}
        assert tools.allowed_roots == (first.resolve(), second.resolve())
        restored = asyncio.run(
            tools.dispatch("code.read", {"path": str(second / "secret.txt")})
        )
        assert restored["ok"] is True
    finally:
        asyncio.run(tools.close())


def test_explicit_roots_survive_config_reload(tmp_path, monkeypatch):
    fixed = tmp_path / "fixed"
    fixed.mkdir()
    other = tmp_path / "other"
    other.mkdir()
    config = tmp_path / "workspaces.json"
    config.write_text(json.dumps({"workspaces": [str(other)]}), encoding="utf-8")
    config.chmod(0o600)
    monkeypatch.setattr(tools_mod, "_workspaces_config_path", lambda: config)

    tools = DeviceTools(fixed)
    assert tools.allowed_roots == (fixed.resolve(),)
    asyncio.run(tools.dispatch("file.info", {"path": "."}))
    assert tools.allowed_roots == (fixed.resolve(),)
    asyncio.run(tools.close())


# --- 4. the config reader must reject "/" -------------------------------------


def test_config_reader_rejects_root_filesystem(tmp_path, monkeypatch):
    config = tmp_path / "workspaces.json"
    config.write_text(json.dumps({"workspaces": ["/"]}), encoding="utf-8")
    config.chmod(0o600)
    monkeypatch.setattr(tools_mod, "_workspaces_config_path", lambda: config)

    with pytest.raises(ToolError) as exc:
        DeviceTools()
    assert exc.value.code == "workspace_root_forbidden"

    with pytest.raises(ToolError) as exc2:
        tools_mod.load_workspace_roots()
    assert exc2.value.code == "workspace_root_forbidden"


# --- 5. PTY master fd must close under a second cancellation ------------------


@pytest.mark.skipif(os.name != "posix", reason="pty is POSIX-only")
def test_pty_double_cancel_keeps_fd_count_stable(tmp_path, monkeypatch):
    import pty as pty_mod

    ws = tmp_path / "ws"
    ws.mkdir()
    opened: list[tuple[int, int]] = []
    real_openpty = pty_mod.openpty

    def tracked_openpty() -> tuple[int, int]:
        pair = real_openpty()
        opened.append(pair)
        return pair

    monkeypatch.setattr(pty_mod, "openpty", tracked_openpty)

    async def scenario() -> None:
        before = set(os.listdir("/proc/self/fd"))
        closed: list[int] = []
        real_close = os.close

        def tracked_close(fd: int) -> None:
            closed.append(fd)
            real_close(fd)

        monkeypatch.setattr(os, "close", tracked_close)
        task = asyncio.create_task(DeviceTools._run_pty("sleep 5", ws, 30.0))
        await asyncio.sleep(0.1)
        task.cancel()
        # Land the second cancellation while the first is unwinding in finally.
        asyncio.get_running_loop().call_later(0.01, task.cancel)
        with pytest.raises(asyncio.CancelledError):
            await task
        after = set(os.listdir("/proc/self/fd"))
        assert len(after) <= len(before) + 1, (before, after)
        assert opened, "pty.openpty was never called"
        master, _slave = opened[0]
        assert master in closed, "pty master fd was never closed"
        monkeypatch.setattr(os, "close", real_close)

    asyncio.run(scenario())


def test_regex_import_has_offline_fallback():
    """Stale installs without `regex` must not crash the bridge child."""
    from pathlib import Path

    from muse_cli_bridge.device import tools

    source = Path(tools.__file__).read_text(encoding="utf-8")
    assert "except ImportError" in source
    assert "regex = None" in source
    assert 'raise ToolError("search_unavailable")' in source
