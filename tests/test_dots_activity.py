import asyncio
import os
import stat

import pytest

from muse_cli_bridge.device.activity import ActivityStore
from muse_cli_bridge.device.tools import DEFAULT_COMMANDS, DeviceTools


def make(tmp_path):
    store = ActivityStore(tmp_path / "state")
    tools = DeviceTools(tmp_path, activity=store, approval_mode="auto")
    return tools, store


def test_commands_advertised():
    for name in ("activity.list", "activity.pause", "activity.resume",
                 "activity.config", "activity.correct", "shell.pause", "shell.resume"):
        assert name in DEFAULT_COMMANDS


def test_timeline_and_correction_persist(tmp_path):
    tools, store = make(tmp_path)
    async def run():
        r = await tools.dispatch("code.list", {}, invoke_id="task-1")
        assert r["ok"]
        r = await tools.dispatch("activity.correct", {"task_id": "task-1", "text": "use X not Y"})
        assert r["ok"], r
        r = await tools.dispatch("activity.list", {"task_id": "task-1"})
        kinds = [e["kind"] for e in r["payload"]["events"]]
        assert kinds == ["started", "completed", "correction"], kinds
    asyncio.run(run())
    # persisted across instances, private perms
    assert ActivityStore(tmp_path / "state").timeline("task-1")
    assert stat.S_IMODE(os.stat(store.timeline_path).st_mode) == 0o600


def test_pause_gate_and_resume(tmp_path):
    tools, store = make(tmp_path)
    async def run():
        assert (await tools.dispatch("activity.pause", {}))["ok"]
        r = await tools.dispatch("code.write", {"path": "a.txt", "content": "x"})
        assert r == {"ok": False, "error": "paused"}
        assert (await tools.dispatch("code.list", {}))["ok"] is False  # paused blocks non-control
        assert (await tools.dispatch("activity.list", {}))["ok"]  # control still works
        assert (await tools.dispatch("activity.resume", {}))["ok"]
        assert (await tools.dispatch("code.write", {"path": "a.txt", "content": "x"}))["ok"]
    asyncio.run(run())
    assert store.config()["paused"] is False


def test_local_opt_in_and_proactive_read_only(tmp_path):
    tools, store = make(tmp_path)
    async def run():
        r = await tools.dispatch("code.write", {"path": "a.txt", "content": "x", "proactive": True})
        assert r == {"ok": False, "error": "proactive_read_only"}
        r = await tools.dispatch("system.run", {"command": "pwd", "proactive": True})
        assert r["ok"], r  # safe read-only form allowed proactively
        assert (await tools.dispatch("activity.config", {"local_opt_in": False,
            "approval_instructions": "ask before sending"}))["ok"]
        r = await tools.dispatch("code.list", {})
        assert r == {"ok": False, "error": "local_opt_in_required"}
        cfg = (await tools.dispatch("activity.config", {}))["payload"]["config"]
        assert cfg["local_opt_in"] is False
        assert cfg["approval_instructions"] == "ask before sending"
    asyncio.run(run())


def test_shell_pause_resume(tmp_path):
    tools, _ = make(tmp_path)
    async def run():
        r = await tools.dispatch("system.run", {"command": "sleep 30", "background": True})
        assert r["ok"], r
        sid = r["payload"]["id"]
        r = await tools.dispatch("shell.pause", {"shell_id": sid})
        assert r["payload"]["paused"] is True
        r = await tools.dispatch("shell.resume", {"shell_id": sid})
        assert r["payload"]["paused"] is False
        assert (await tools.dispatch("shell.kill", {"shell_id": sid}))["ok"]
    asyncio.run(run())
