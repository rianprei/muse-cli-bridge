"""Offline tests for the wave-1 local-device tool expansion."""

from __future__ import annotations

import asyncio
import json
import os
import shutil
import time

import pytest
from muse_cli_bridge import cli
from muse_cli_bridge.device import tools as tools_mod
from muse_cli_bridge.device.framing import (
    ControlMessageDecoder,
    decode_service,
    decode_service_frame,
    decode_transport_frame,
)
from muse_cli_bridge.device.link import DeviceLink
from muse_cli_bridge.device.tools import (
    DEFAULT_COMMANDS,
    MUTATING_COMMANDS,
    DeviceTools,
    ToolError,
    load_workspace_roots,
)
from muse_cli_bridge.workflow import EventLog

NEW_READ_ONLY = {"code.search", "file.info", "git.status", "git.diff"}
NEW_MUTATING = {"code.delete", "code.rename", "code.mkdir", "code.copy"}

SAFE_GIT = ("-c", "core.fsmonitor=false", "-c", "core.pager=cat")
GIT_STATUS_ARGV = ("git", *SAFE_GIT, "--no-optional-locks", "status", "--short")
GIT_DIFF_ARGV = ("git", *SAFE_GIT, "--no-optional-locks", "diff", "--stat")


class FakeWorkflow:
    """Only the approval surface DeviceTools uses; no engine, no network."""

    log = None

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

    async def approve(self, approval_id, decision):
        record = self.approvals[approval_id]
        record["status"] = "approved" if decision == "yes" else "denied"
        return {"approval_id": approval_id, "status": record["status"]}


def approved_tools(ws, *, event_log=None, wait_s: float = 1.0):
    workflow = FakeWorkflow()
    holder: list[DeviceTools] = []

    async def approver(approval_id: str, _command: str) -> None:
        await holder[0].approve(approval_id, "yes")

    tools = DeviceTools(
        ws,
        workflow=workflow,
        event_log=event_log,
        on_approval=approver,
        approval_wait_s=wait_s,
    )
    holder.append(tools)
    return tools, workflow


def _workspace(tmp_path):
    ws = tmp_path / "ws"
    (ws / "src").mkdir(parents=True)
    (ws / "src" / "a.txt").write_text("needle\nsecond line\n", encoding="utf-8")
    (ws / "src" / "b.txt").write_text("needle upper\n", encoding="utf-8")
    return ws


# --- 1. safe-command allowlist ----------------------------------------------


ALLOWED_FORMS = [
    ("pwd", ("pwd",)),
    ("ls", ("ls",)),
    ("ls -la", ("ls", "-la")),
    ("ls -l src", ("ls", "-l", "@src")),
    ("cat src/a.txt", ("cat", "@file")),
    ("git status", GIT_STATUS_ARGV),
    ("git diff --stat", GIT_DIFF_ARGV),
    (
        "rg needle src/a.txt",
        ("rg", "--color", "never", "--no-heading", "-n", "-e", "needle", "--", "@file"),
    ),
]


def test_safe_command_forms_run_without_approval_and_are_audited(tmp_path, monkeypatch):
    ws = _workspace(tmp_path)
    captured: list[tuple[tuple[str, ...], float]] = []

    async def fake_run(argv, cwd, timeout_s):
        captured.append((tuple(argv), timeout_s))
        return {"exit_code": 0, "stdout": "STUB", "stderr": "", "killed": False}

    monkeypatch.setattr(DeviceTools, "_run_argv", staticmethod(fake_run))
    expected_forms = []

    for text, expected in ALLOWED_FORMS:
        log = EventLog(tmp_path / f"events-{len(captured)}.jsonl")
        tools = DeviceTools(ws, event_log=log)
        result = asyncio.run(tools.dispatch("system.run", {"command": text}))
        assert result == {"ok": True, "payload": {"exit_code": 0, "stdout": "STUB", "stderr": "", "killed": False}}, text
        argv, timeout_s = captured[-1]
        assert timeout_s == 120.0
        replacements = {"@src": str(ws / "src"), "@file": str(ws / "src" / "a.txt")}
        want = tuple(replacements.get(item, item) for item in expected)
        assert argv == want, (text, argv, want)
        events = log.replay()
        allowed = [e for e in events if e["kind"] == "command.auto_allowed"]
        assert len(allowed) == 1, text
        assert allowed[0]["payload"]["form"] in {
            "pwd", "ls", "cat", "git_status", "git_diff_stat", "rg"
        }
        assert set(allowed[0]["payload"]) == {"form", "tool"}
        expected_forms.append(allowed[0]["payload"]["form"])
        asyncio.run(tools.close())

    assert expected_forms == ["pwd", "ls", "ls", "ls", "cat", "git_status", "git_diff_stat", "rg"]


INJECTION_FORMS = [
    "pwd; rm -rf x",
    "pwd | sh",
    "pwd & echo x",
    "echo $HOME",
    "echo `whoami`",
    "cat src/a.txt > src/b.txt",
    "cat src/a.txt < src/b.txt",
    "pwd\necho bad",
    "cat 'src/a.txt;echo bad'",
    "ls -R",
    "git push",
    "git status --porcelain",
    "git diff",
    "rg -n needle src/a.txt",
    "sudo pwd",
    "/bin/pwd",
    "cat ../secret.txt",
    "cat escape",
]


def test_injection_and_unlisted_forms_still_require_approval(tmp_path):
    ws = _workspace(tmp_path)
    outside = tmp_path / "secret.txt"
    outside.write_text("OUTSIDE_SECRET", encoding="utf-8")
    (ws / "escape").symlink_to(outside)
    workflow = FakeWorkflow()
    tools = DeviceTools(ws, workflow=workflow, approval_wait_s=0.01)
    for text in INJECTION_FORMS:
        result = asyncio.run(tools.dispatch("system.run", {"command": text}))
        assert result == {"ok": False, "error": "approval_timeout"}, text
        assert workflow.counter > 0
    assert outside.read_text(encoding="utf-8") == "OUTSIDE_SECRET"
    asyncio.run(tools.close())


def test_extended_timeout_pty_and_background_need_approval(tmp_path, monkeypatch):
    ws = _workspace(tmp_path)
    seen: list[tuple[str, float]] = []

    async def fake_run_once(command, cwd, timeout_s):
        seen.append((command, timeout_s))
        return {"exit_code": 0, "stdout": "", "stderr": "", "killed": False}

    monkeypatch.setattr(DeviceTools, "_run_once", staticmethod(fake_run_once))
    tools, workflow = approved_tools(ws)
    for extra in ({"timeout_s": 600}, {"pty": True}, {"background": True}, {"timeout_ms": 200000}):
        before = workflow.counter
        result = asyncio.run(tools.dispatch("system.run", {"command": "pwd", **extra}))
        assert result["ok"] is True, extra
        assert workflow.counter == before + 1, extra
    assert seen == [("pwd", 600.0), ("pwd", 200.0)], seen
    asyncio.run(tools.close())


def test_real_safe_commands_execute_without_approval(tmp_path):
    ws = _workspace(tmp_path)
    tools = DeviceTools(ws)
    listed = asyncio.run(tools.dispatch("system.run", {"command": "pwd"}))
    assert listed["ok"] is True
    assert str(ws) in listed["payload"]["stdout"]

    read = asyncio.run(tools.dispatch("system.run", {"command": "cat src/a.txt"}))
    assert read["ok"] is True
    assert "needle" in read["payload"]["stdout"]

    if shutil.which("rg"):
        searched = asyncio.run(
            tools.dispatch("system.run", {"command": "rg needle src/a.txt"})
        )
        assert searched["ok"] is True
        assert "needle" in searched["payload"]["stdout"]
    asyncio.run(tools.close())


# --- 2. new file tools -------------------------------------------------------


def test_file_mutation_tools_require_approval_and_work(tmp_path):
    ws = _workspace(tmp_path)
    log = EventLog(tmp_path / "events.jsonl")

    denied = DeviceTools(ws, event_log=log)
    for command, params in (
        ("code.delete", {"path": "src/b.txt"}),
        ("code.rename", {"src": "src/a.txt", "dst": "src/c.txt"}),
        ("code.mkdir", {"path": "new/deep"}),
        ("code.copy", {"src": "src/a.txt", "dst": "src/d.txt"}),
    ):
        result = asyncio.run(denied.dispatch(command, params))
        assert result == {"ok": False, "error": "approval_required"}, command
    assert (ws / "src" / "b.txt").exists()

    tools, workflow = approved_tools(ws, event_log=log)
    deleted = asyncio.run(tools.dispatch("code.delete", {"path": "src/b.txt"}))
    assert deleted == {"ok": True, "payload": {"path": "src/b.txt", "deleted": True}}
    assert not (ws / "src" / "b.txt").exists()

    renamed = asyncio.run(
        tools.dispatch("code.rename", {"src": "src/a.txt", "dst": "src/c.txt"})
    )
    assert renamed["ok"] is True
    assert (ws / "src" / "c.txt").exists()

    made = asyncio.run(tools.dispatch("code.mkdir", {"path": "new/deep"}))
    assert made == {"ok": True, "payload": {"path": "new/deep", "created": True}}
    assert (ws / "new" / "deep").is_dir()

    copied = asyncio.run(
        tools.dispatch("code.copy", {"src": "src/c.txt", "dst": "src/d.txt"})
    )
    assert copied["ok"] is True
    assert (ws / "src" / "d.txt").read_text(encoding="utf-8") == "needle\nsecond line\n"
    assert workflow.counter == 4

    dumped = json.dumps(log.replay())
    assert "needle" not in dumped
    asyncio.run(denied.close())
    asyncio.run(tools.close())


def test_file_mutation_tools_reject_escapes_and_links(tmp_path):
    ws = _workspace(tmp_path)
    outside = tmp_path / "secret.txt"
    outside.write_text("OUTSIDE_SECRET", encoding="utf-8")
    (ws / "escape").symlink_to(outside)
    os.link(outside, ws / "hard")
    tools, _workflow = approved_tools(ws)

    cases = [
        ("code.delete", {"path": "../secret.txt"}, "path_outside_workspace"),
        ("code.delete", {"path": "hard"}, "unsafe_file"),
        ("code.rename", {"src": "src/a.txt", "dst": "../stolen"}, "path_outside_workspace"),
        ("code.rename", {"src": "escape", "dst": "src/x"}, "path_outside_workspace"),
        ("code.mkdir", {"path": "../made"}, "path_outside_workspace"),
        ("code.copy", {"src": "src/a.txt", "dst": "../stolen"}, "path_outside_workspace"),
        ("code.copy", {"src": "escape", "dst": "src/x"}, "path_outside_workspace"),
    ]
    for command, params, error in cases:
        result = asyncio.run(tools.dispatch(command, params))
        assert result == {"ok": False, "error": error}, (command, params, result)
    assert outside.read_text(encoding="utf-8") == "OUTSIDE_SECRET"
    assert not (tmp_path / "stolen").exists()
    asyncio.run(tools.close())


def test_file_info_is_read_only(tmp_path):
    ws = _workspace(tmp_path)
    ws.chmod(0o755)
    (ws / "src" / "a.txt").chmod(0o640)
    (ws / "escape").symlink_to(tmp_path / "secret.txt")
    tools = DeviceTools(ws)

    info = asyncio.run(tools.dispatch("file.info", {"path": "src/a.txt"}))
    assert info["ok"] is True
    assert info["payload"]["is_file"] is True
    assert info["payload"]["is_dir"] is False
    assert info["payload"]["size"] == len("needle\nsecond line\n")
    assert info["payload"]["mode"] == oct(0o640)

    directory = asyncio.run(tools.dispatch("file.info", {"path": "src"}))
    assert directory["payload"]["is_dir"] is True

    missing = asyncio.run(tools.dispatch("file.info", {"path": "nope"}))
    assert missing == {
        "ok": True,
        "payload": {
            "path": "nope", "exists": False, "is_dir": False,
            "is_file": False, "size": 0, "mode": "",
        },
    }
    escape = asyncio.run(tools.dispatch("file.info", {"path": "escape"}))
    assert escape == {"ok": False, "error": "path_outside_workspace"}
    asyncio.run(tools.close())


def test_git_tools_are_auto_allowed_and_use_argv(tmp_path, monkeypatch):
    ws = _workspace(tmp_path)
    captured: list[tuple[tuple[str, ...], float]] = []

    async def fake_run(argv, cwd, timeout_s):
        captured.append((tuple(argv), timeout_s))
        return {"exit_code": 0, "stdout": "OK", "stderr": "", "killed": False}

    monkeypatch.setattr(DeviceTools, "_run_argv", staticmethod(fake_run))
    tools = DeviceTools(ws)
    expected = {
        "git.status": GIT_STATUS_ARGV,
        "git.diff": GIT_DIFF_ARGV,
    }
    for command in ("git.status", "git.diff"):
        result = asyncio.run(tools.dispatch(command, {}))
        assert result == {"ok": True, "payload": {"exit_code": 0, "stdout": "OK", "stderr": "", "killed": False}}
        assert captured[-1][0] == expected[command]
        assert captured[-1][1] == 30.0
    escape = asyncio.run(tools.dispatch("git.status", {"path": "../"}))
    assert escape == {"ok": False, "error": "path_outside_workspace"}
    asyncio.run(tools.close())


def test_code_search_bounded_regex(tmp_path):
    ws = _workspace(tmp_path)
    tools = DeviceTools(ws)

    found = asyncio.run(tools.dispatch("code.search", {"query": r"needle"}))
    assert found["ok"] is True
    paths = {item["path"] for item in found["payload"]["matches"]}
    assert paths == {"src/a.txt", "src/b.txt"}
    assert all(item["line"] == 1 for item in found["payload"]["matches"])

    ci = asyncio.run(
        tools.dispatch("code.search", {"query": r"^NEEDLE UPPER$", "ignore_case": True})
    )
    assert [item["path"] for item in ci["payload"]["matches"]] == ["src/b.txt"]

    limited = asyncio.run(tools.dispatch("code.search", {"query": "e", "limit": 1}))
    assert limited["payload"]["count"] == 1
    assert limited["payload"]["truncated"] is True

    invalid = asyncio.run(tools.dispatch("code.search", {"query": "["}))
    assert invalid == {"ok": False, "error": "invalid_pattern"}
    escape = asyncio.run(tools.dispatch("code.search", {"query": "x", "path": "../"}))
    assert escape == {"ok": False, "error": "path_outside_workspace"}
    asyncio.run(tools.close())


# --- 3. pty and timeout ------------------------------------------------------


def test_pty_setup_and_timeout_propagation(tmp_path, monkeypatch):
    ws = _workspace(tmp_path)
    seen: list[tuple[str, float]] = []

    async def fake_pty(command, cwd, timeout_s):
        seen.append((command, timeout_s))
        return {"exit_code": 0, "stdout": "PTY", "stderr": "", "killed": False, "pty": True}

    monkeypatch.setattr(DeviceTools, "_run_pty", staticmethod(fake_pty))
    tools, workflow = approved_tools(ws)
    result = asyncio.run(
        tools.dispatch("system.run", {"command": "printf PTY", "pty": True, "timeout_s": 300})
    )
    assert result["ok"] is True
    assert result["payload"]["pty"] is True
    assert workflow.counter == 1
    assert seen == [("printf PTY", 300.0)]
    asyncio.run(tools.close())


@pytest.mark.skipif(os.name != "posix", reason="pty is POSIX-only")
def test_real_pty_output_and_timeout(tmp_path):
    ws = _workspace(tmp_path)
    tools, _workflow = approved_tools(ws)

    printed = asyncio.run(
        tools.dispatch("system.run", {"command": "printf PTY_MARKER", "pty": True, "timeout_s": 10})
    )
    assert printed["ok"] is True
    assert printed["payload"]["pty"] is True
    assert "PTY_MARKER" in printed["payload"]["stdout"]

    started = time.monotonic()
    killed = asyncio.run(
        tools.dispatch("system.run", {"command": "sleep 5", "pty": True, "timeout_s": 1})
    )
    assert killed["ok"] is True
    assert killed["payload"]["killed"] is True
    assert time.monotonic() - started < 4
    asyncio.run(tools.close())


@pytest.mark.skipif(os.name != "posix", reason="pty is POSIX-only")
def test_cancelled_pty_reaps_its_process_group(tmp_path):
    ws = _workspace(tmp_path)
    pidfile = tmp_path / "pty.pid"
    tools, _workflow = approved_tools(ws)

    async def scenario() -> None:
        task = asyncio.create_task(
            tools.dispatch(
                "system.run",
                {
                    "command": f"echo $$ > {pidfile}; sleep 100000",
                    "pty": True,
                    "timeout_s": 60,
                },
            )
        )
        deadline = time.monotonic() + 4
        while time.monotonic() < deadline:
            if pidfile.exists() and pidfile.read_text().strip().isdigit():
                break
            await asyncio.sleep(0.02)
        else:
            pytest.fail("pty child never started")
        pgid = int(pidfile.read_text().strip())
        task.cancel()
        with pytest.raises(asyncio.CancelledError):
            await task
        deadline = time.monotonic() + 4
        while time.monotonic() < deadline:
            try:
                os.killpg(pgid, 0)
            except ProcessLookupError:
                break
            await asyncio.sleep(0.02)
        else:
            pytest.fail("pty process group survived cancellation")

    asyncio.run(scenario())
    asyncio.run(tools.close())


# --- 4. workspace config -----------------------------------------------------


def test_workspaces_config_multiple_roots(tmp_path, monkeypatch):
    first = tmp_path / "first"
    second = tmp_path / "second"
    first.mkdir()
    second.mkdir()
    (second / "there.txt").write_text("SECOND", encoding="utf-8")
    config = tmp_path / "workspaces.json"
    config.write_text(json.dumps({"workspaces": [str(first), str(second)]}), encoding="utf-8")
    config.chmod(0o600)
    monkeypatch.setattr(tools_mod, "_workspaces_config_path", lambda: config)

    tools = DeviceTools()
    assert tools.allowed_roots == (first.resolve(), second.resolve())
    assert tools.workspace == first.resolve()
    result = asyncio.run(tools.dispatch("code.read", {"path": "there.txt"}))
    assert "SECOND" in result["payload"]["content"]
    info = asyncio.run(tools.dispatch("file.info", {"path": "there.txt"}))
    assert info["payload"]["path"] == "there.txt"
    escape = asyncio.run(tools.dispatch("code.read", {"path": "../secret"}))
    assert escape == {"ok": False, "error": "path_outside_workspace"}
    asyncio.run(tools.close())


def test_workspace_config_permissions_and_validation(tmp_path, monkeypatch):
    root = tmp_path / "root"
    root.mkdir()
    config = tmp_path / "workspaces.json"
    monkeypatch.setattr(tools_mod, "_workspaces_config_path", lambda: config)

    config.write_text(json.dumps([str(root)]), encoding="utf-8")
    config.chmod(0o644)
    with pytest.raises(ToolError, match="insecure_workspace_config"):
        DeviceTools()

    config.chmod(0o600)
    config.write_text(json.dumps([str(root), str(tmp_path / "missing")]), encoding="utf-8")
    with pytest.raises(ToolError, match="invalid_workspace"):
        DeviceTools()

    config.write_text("{not json", encoding="utf-8")
    with pytest.raises(ToolError, match="invalid_workspace_config"):
        DeviceTools()

    assert load_workspace_roots(root) == (root.resolve(),)
    tools = DeviceTools(allowed_roots=[root, root])
    assert tools.allowed_roots == (root.resolve(),)
    asyncio.run(tools.close())


def test_cli_factory_honours_workspaces_config(tmp_path, monkeypatch):
    root = tmp_path / "root"
    root.mkdir()
    config = tmp_path / "workspaces.json"
    config.write_text(json.dumps([str(root)]), encoding="utf-8")
    config.chmod(0o600)
    monkeypatch.setattr(tools_mod, "_workspaces_config_path", lambda: config)

    class Auth:
        def vm_credentials(self):
            return {"vm_id": "vm", "vm_auth_token": "SECRET"}

        def node_id(self):
            return "node"

    monkeypatch.setattr(cli, "_device_auth_factory", lambda: Auth(), raising=False)
    monkeypatch.setattr(
        cli, "_device_workflow_factory", lambda *a, **k: FakeWorkflow(), raising=False
    )
    link = cli._device_link_factory()
    assert link.tools.allowed_roots == (root.resolve(),)
    asyncio.run(link.close())


# --- registration ------------------------------------------------------------


def test_all_new_names_are_registered_in_commands_v2():
    expected = NEW_READ_ONLY | NEW_MUTATING
    assert expected <= set(DEFAULT_COMMANDS)
    assert NEW_MUTATING <= MUTATING_COMMANDS
    assert not NEW_READ_ONLY & MUTATING_COMMANDS

    class Transport:
        def __init__(self):
            self.sent: list[bytes] = []

        async def send_frames(self, frames):
            self.sent.extend(frames)

        async def close(self):
            return None

    transport = Transport()
    link = DeviceLink(
        {"vm_id": "vm", "vm_auth_token": "SECRET"},
        "node",
        transport=transport,
    )
    asyncio.run(link._open_control())
    decoder = ControlMessageDecoder()
    register = None
    for frame in transport.sent:
        _tid, _idx, _count, record = decode_transport_frame(frame)
        _service, service_frame = decode_service(record)
        for message in decoder.feed(decode_service_frame(service_frame)["body"]):
            if message.get("method") == "link.register":
                register = message
    assert register is not None
    assert expected <= set(register["params"]["commands_v2"])
    assert "pty" in register["params"]["commands_v2"]["system.run"]["optional"]


@pytest.fixture(autouse=True)
def _isolated_approval_home(tmp_path, monkeypatch):
    """These tests assume the default on-request posture, not the operator's."""
    home = tmp_path / "home"
    home.mkdir(exist_ok=True)
    monkeypatch.setenv("HOME", str(home))
