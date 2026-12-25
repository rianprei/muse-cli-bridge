"""Tests for the JSON-lines TUI bridge core (Task 2).

Everything is injected: a fake engine and fake CLI runners. No real muse-cli,
subnetwork, subprocess or credential value is used by any test.
"""

from __future__ import annotations

import asyncio
import json
import re
import sys
from pathlib import Path

import pytest
from muse_cli_bridge.models import Health

# Upstream ``muse_cli.bridge.METHODS`` — exactly 24 names.
UPSTREAM_METHODS = (
    "connect", "login", "sessions", "open", "history", "send", "new_chat",
    "session_op", "status", "feed", "feed_react", "goals", "goal", "ideas",
    "idea", "idea_exec", "tasks", "task_runs", "email", "email_thread",
    "files", "download", "ping", "shutdown",
)

# The 18 names added by Task 3 (full surface + raw gateway escape hatch).
NEW_METHODS = (
    "voices", "voice", "peers", "unread", "seen", "wake", "export_data",
    "task_run", "feed_prompt", "session_start", "session_rename",
    "session_pin", "session_unpin", "session_archive", "session_unarchive",
    "session_delete", "watch", "raw",
)
# Task 4 adds workflow methods handled locally by TuiBridge (no subprocess).
# ``goal`` already exists in UPSTREAM_METHODS, so only four names are new.
WORKFLOW_METHODS = ("event_log", "replay", "plan", "grill")
# Task 5 adds approvals, background agents, worktrees and memory (all local).
AGENT_METHODS = (
    "request_approval", "approve", "background", "cancel_agent",
    "remember", "recall", "worktree",
)
ALL_METHODS = UPSTREAM_METHODS + NEW_METHODS + WORKFLOW_METHODS + AGENT_METHODS

# Python method name -> real ``muse-cli`` command (kebab-case for multiword).
COMMAND_TABLE = {
    "export_data": "export-data",
    "task_run": "task-run",
    "feed_prompt": "feed-prompt",
    "session_start": "session-start",
    "session_rename": "session-rename",
    "session_pin": "session-pin",
    "session_unpin": "session-unpin",
    "session_archive": "session-archive",
    "session_unarchive": "session-unarchive",
    "session_delete": "session-delete",
}

ROUTES_PATH = (
    Path(__file__).resolve().parents[1]
    / "src/muse_cli_bridge/engines/assets/routes.json"
)


def _sampled_methods():
    """Sample 10 of the 402 gateway methods for offline raw tests."""
    data = json.loads(ROUTES_PATH.read_text(encoding="utf-8"))
    return tuple(r["method"] for r in data[:10])


SAMPLED_ROUTES = _sampled_methods()


class FakeEngine:
    """Stand-in for NoiseEngine: capabilities + health + close."""

    name = "fake"

    def capabilities(self) -> frozenset[str]:
        return frozenset({"chat", "goals"})

    async def health(self) -> Health:
        return Health(status="ok", detail="")

    async def close(self) -> None:
        self.closed = True


class OkRunner:
    """Fake CliRunner: records the call and returns a fixed safe result."""

    def __init__(self, result: dict | None = None) -> None:
        self.result = result if result is not None else {"voices": ["v1"]}
        self.calls: list[tuple[str, list[str]]] = []

    async def run(self, command: str, args: list[str], timeout: float | None = None) -> dict:
        self.calls.append((command, args))
        return self.result


def _workflow_for(tmp_path):
    """Offline workflow + log so mutating methods may delegate through the gate."""
    from muse_cli_bridge.workflow import EventLog, Workflow

    log = EventLog(tmp_path / "events.jsonl")
    return Workflow(FakeEngine(), log), log


# A known read-only route used by raw tests that must reach delegation.
GET_ROUTE = "vault.luks_status"


def test_methods_cover_the_full_command_surface():
    from muse_cli_bridge.tui_bridge import METHODS

    assert isinstance(METHODS, tuple)
    assert METHODS == ALL_METHODS
    assert len(METHODS) == 53
    assert set(UPSTREAM_METHODS) <= set(METHODS)
    assert set(NEW_METHODS) <= set(METHODS)
    assert set(WORKFLOW_METHODS) <= set(METHODS)
    assert set(AGENT_METHODS) <= set(METHODS)


async def test_initialize_reports_injected_engine():
    from muse_cli_bridge.tui_bridge import TuiBridge

    bridge = TuiBridge(engine=FakeEngine())
    frame = await bridge.handle({"id": 1, "method": "initialize", "params": {}})

    assert frame["id"] == 1
    assert "error" not in frame
    result = frame["result"]
    assert result["engine"] == "fake"
    assert set(result["capabilities"]) == {"chat", "goals"}
    assert result["health"]["status"] == "ok"
    assert result["methods"] == list(ALL_METHODS)


async def test_unknown_method_returns_fixed_error():
    from muse_cli_bridge.tui_bridge import TuiBridge

    bridge = TuiBridge()  # no runner: the 42 known names may delegate, this one may not
    frame = await bridge.handle({"id": 2, "method": "definitely_not_a_method"})

    assert frame["id"] == 2
    assert "result" not in frame
    assert frame["error"] == {"kind": "bad_request", "message": "unknown method"}


async def test_delegated_method_uses_fake_runner():
    from muse_cli_bridge.tui_bridge import TuiBridge

    runner = OkRunner()
    bridge = TuiBridge(cli_runner=runner)
    frame = await bridge.handle({"id": 3, "method": "voices", "params": {}})

    assert frame == {"id": 3, "result": {"voices": ["v1"]}}
    assert runner.calls == [("voices", [])]


async def test_delegated_stderr_never_reaches_result():
    """Review focus: runner stderr (a secret) must never enter the frame."""
    from muse_cli_bridge.tui_bridge import TuiBridge

    secret = "SUPERSECRET_COOKIE_VALUE_9f3a"

    class LeakyRunner:
        async def run(self, command: str, args: list[str], timeout: float | None = None) -> dict:
            return {"stderr": secret, "exit_code": 1}

    bridge = TuiBridge(cli_runner=LeakyRunner())
    frame = await bridge.handle({"id": 4, "method": "voices", "params": {}})

    assert frame["id"] == 4
    assert "result" not in frame
    serialized = json.dumps(frame)
    assert secret not in serialized
    assert "stderr" not in serialized
    assert frame["error"] == {"kind": "delegation", "message": "command failed"}


async def test_runner_exception_never_reaches_result():
    from muse_cli_bridge.tui_bridge import TuiBridge

    class ExplodingRunner:
        async def run(self, command: str, args: list[str], timeout: float | None = None) -> dict:
            raise RuntimeError("boom with secret")

    bridge = TuiBridge(cli_runner=ExplodingRunner())
    frame = await bridge.handle({"id": 5, "method": "voices"})

    assert frame["id"] == 5
    assert "result" not in frame
    assert frame["error"] == {"kind": "delegation", "message": "command failed"}


async def test_close_closes_engine():
    from muse_cli_bridge.tui_bridge import TuiBridge

    engine = FakeEngine()
    bridge = TuiBridge(engine=engine)
    await bridge.close()
    assert engine.closed is True


async def test_default_runner_delegates_via_exec_without_shell(monkeypatch):
    """No injected runner: allowlisted method runs via exec, stderr discarded."""
    from muse_cli_bridge.tui_bridge import TuiBridge

    captured: dict = {}

    class FakeProc:
        returncode = 0

        async def communicate(self):
            # Real muse-cli feed prints an array; the runner wraps it as units.
            return json.dumps([{"id": "u1"}]).encode("utf-8"), b""

    async def fake_exec(*argv, **kwargs):
        captured["argv"] = argv
        captured["kwargs"] = kwargs
        return FakeProc()

    monkeypatch.setattr(asyncio, "create_subprocess_exec", fake_exec)

    bridge = TuiBridge()
    frame = await bridge.handle({"id": 6, "method": "feed", "params": {"limit": 2}})

    assert frame == {"id": 6, "result": {"units": [{"id": "u1"}]}}
    assert captured["argv"] == ("muse-cli", "feed", "--limit=2")
    assert captured["kwargs"]["stderr"] == asyncio.subprocess.DEVNULL
    assert "shell" not in captured["kwargs"]


async def test_default_runner_allowlist_blocks_unspawned_command(monkeypatch):
    """A genuinely non-allowlisted method is rejected before any spawn.

    Regression: using ``voices`` here became vacuous once it was allowlisted —
    the fake ``no_spawn`` AssertionError was swallowed by ``handle`` and the
    test still passed. Use a name that is truly outside the 42-command surface
    and assert the fixed rejection error.
    """
    from muse_cli_bridge.tui_bridge import UNKNOWN_METHOD, TuiBridge

    spawned: list[tuple] = []

    def no_spawn(*argv, **kwargs):
        spawned.append((argv, kwargs))
        raise AssertionError("subprocess must not be spawned")

    monkeypatch.setattr(asyncio, "create_subprocess_exec", no_spawn)

    bridge = TuiBridge()
    frame = await bridge.handle({"id": 8, "method": "not_a_real_method"})

    assert frame["id"] == 8
    assert "result" not in frame
    assert frame["error"] == UNKNOWN_METHOD
    assert spawned == []


# --- fix round 1 ---------------------------------------------------------------


def _blocking_proc_factory(state, entered: asyncio.Event):
    """A child whose communicate() blocks forever until it is cancelled/killed."""

    class BlockingProc:
        returncode = -9

        async def communicate(self):
            entered.set()
            await asyncio.Event().wait()
            return b"{}", b""

        def kill(self):
            state["killed"] += 1

        async def wait(self):
            state["waited"] += 1
            return 0

    async def fake_exec(*argv, **kwargs):
        return BlockingProc()

    return fake_exec


async def test_runner_cancellation_kills_child_and_reaps(monkeypatch):
    """Cancelling the communicate() await must kill and reap, not orphan."""
    from muse_cli_bridge import tui_bridge as tb

    state = {"killed": 0, "waited": 0}
    entered = asyncio.Event()
    monkeypatch.setattr(
        asyncio, "create_subprocess_exec", _blocking_proc_factory(state, entered)
    )

    task = asyncio.create_task(tb.CliRunner(timeout=5).run("sessions", []))
    await asyncio.wait_for(entered.wait(), 1)  # ensure we are inside communicate()
    task.cancel()

    with pytest.raises(asyncio.CancelledError):
        await task
    assert state["killed"] == 1
    assert state["waited"] == 1


async def test_runner_timeout_kills_child_and_reaps(monkeypatch):
    """A hung child is bounded by the runner timeout and cleaned up."""
    from muse_cli_bridge import tui_bridge as tb

    state = {"killed": 0, "waited": 0}
    entered = asyncio.Event()
    monkeypatch.setattr(
        asyncio, "create_subprocess_exec", _blocking_proc_factory(state, entered)
    )

    # Outer guard keeps a pre-fix (unbounded) failure fast instead of hanging.
    with pytest.raises(TimeoutError):
        await asyncio.wait_for(tb.CliRunner(timeout=0.01).run("sessions", []), 1)
    assert state["killed"] == 1
    assert state["waited"] == 1


async def test_run_emits_ready_and_handles_one_frame(monkeypatch):
    """run() speaks the upstream startup event before the first response."""
    from muse_cli_bridge.tui_bridge import TuiBridge

    class FakeStdin:
        def __init__(self, lines):
            self._lines = iter(lines)

        def readline(self):
            return next(self._lines, "")

    class FakeStdout:
        def __init__(self):
            self.lines: list[str] = []

        def write(self, text):
            self.lines.append(text)

        def flush(self):
            pass

    stdin = FakeStdin(['{"id": 1, "method": "ping", "params": {}}\n'])
    stdout = FakeStdout()
    monkeypatch.setattr(sys, "stdin", stdin)
    monkeypatch.setattr(sys, "stdout", stdout)

    await TuiBridge().run()

    lines = [json.loads(raw) for raw in stdout.lines]
    assert lines[0]["event"] == "ready"
    assert isinstance(lines[0]["data"]["version"], str)
    assert lines[0]["data"]["demo"] is False
    assert lines[1] == {"id": 1, "result": {"pong": True}}


async def test_non_dict_params_rejected():
    from muse_cli_bridge.tui_bridge import TuiBridge

    frame = await TuiBridge().handle({"id": 10, "method": "ping", "params": "nope"})

    assert frame == {"id": 10, "error": {"kind": "bad_request", "message": "invalid request"}}


async def test_initialize_never_leaks_health_detail():
    """Zero-secret rule is absolute, even though Health is documented safe."""
    from muse_cli_bridge.tui_bridge import TuiBridge

    secret = "HEALTH_DETAIL_SECRET_7c1d"

    class LeakyEngine(FakeEngine):
        async def health(self):
            return Health(status="ok", detail=secret)

    frame = await TuiBridge(engine=LeakyEngine()).handle({"id": 11, "method": "initialize"})

    assert secret not in json.dumps(frame)
    assert frame["result"]["health"] == {"status": "ok"}


# --- task 3: full 42-command surface + raw gateway ------------------------------


def test_full_surface_is_delegable_and_allowlisted():
    """The runner allowlist is the union of bridge names, CLI names and session ops.

    The four first-boot names are answered locally, so they stay in METHODS
    (the advertised 53) but are absent from DELEGABLE. Everything the bridge
    can actually delegate must be spawnable by CliRunner with its default
    allowlist -- otherwise every mapped method fails with "command not
    allowed" before a child is even started.
    """
    from muse_cli_bridge.tui_bridge import (
        BOOTSTRAP_LOCAL,
        COMMANDS,
        DELEGABLE,
        METHODS,
        SESSION_OPS,
        CliRunner,
    )

    assert len(METHODS) == 53
    assert set(ALL_METHODS) == set(METHODS)
    assert BOOTSTRAP_LOCAL <= set(METHODS)
    assert set(METHODS) - BOOTSTRAP_LOCAL == set(DELEGABLE)
    assert not (BOOTSTRAP_LOCAL & set(DELEGABLE))

    expected = (
        set(METHODS)
        | set(COMMANDS.values())
        | {f"session-{op}" for op in SESSION_OPS}
    )
    assert CliRunner().allowlist == expected
    assert BOOTSTRAP_LOCAL <= CliRunner().allowlist  # harmless: never delegated
    assert set(COMMANDS.values()) <= CliRunner().allowlist
    assert {f"session-{op}" for op in SESSION_OPS} <= CliRunner().allowlist


@pytest.mark.parametrize("method", [m for m in NEW_METHODS if m != "raw"])
async def test_new_command_delegates_via_fake_runner(method, tmp_path):
    """Each of the 17 new commands (raw tested separately) delegates cleanly."""
    from muse_cli_bridge import tui_bridge as tb

    runner = OkRunner(result={"ok": True})
    workflow, log = _workflow_for(tmp_path)
    bridge = tb.TuiBridge(cli_runner=runner, event_log=log, workflow=workflow)
    first = await bridge.handle({"id": 100, "method": method, "params": {}})
    if "approval_id" in first.get("result", {}):
        aid = first["result"]["approval_id"]
        assert await workflow.approve(aid, "approve")
        frame = await bridge.handle(
            {"id": 100, "method": method, "params": {"approval_id": aid}}
        )
    else:
        frame = first

    assert frame == {"id": 100, "result": {"ok": True}}
    assert runner.calls == [(tb.COMMANDS.get(method, method), [])]


async def test_new_command_maps_params_to_flags():
    """A new command maps its params to shell-free --flag=value argv."""
    from muse_cli_bridge import tui_bridge as tb

    runner = OkRunner(result={"ok": True})
    bridge = tb.TuiBridge(cli_runner=runner)
    await bridge.handle(
        {"id": 101, "method": "session_start", "params": {"title": "Trip", "limit": 3}}
    )

    assert runner.calls == [("session-start", ["--title=Trip", "--limit=3"])]


async def test_raw_success_with_body_and_params():
    """raw delegates to muse-cli raw <method> --body <json> --param k=v."""
    from muse_cli_bridge import tui_bridge as tb
    from muse_cli_bridge.tui_bridge import TuiBridge

    class RawRunner:
        def __init__(self):
            self.calls: list[tuple[str, list[str]]] = []

        async def run(self, command: str, args: list[str], timeout: float | None = None) -> dict:
            self.calls.append((command, args))
            return {"ok": True, "result": {"answer": 42}, "stderr": ""}

    runner = RawRunner()
    bridge = TuiBridge(cli_runner=runner, gateway_methods=frozenset(SAMPLED_ROUTES))
    target = GET_ROUTE  # read-only route: no approval gate
    assert target in tb.GATEWAY_METHODS
    frame = await bridge.handle(
        {
            "id": 200,
            "method": "raw",
            "params": {
                "method": target,
                "body": {"limit": 5},
                "params": {"thread_id": "abc"},
                "timeout": 12.0,
            },
        }
    )

    assert frame["id"] == 200
    assert "error" not in frame
    assert frame["result"] == {"ok": True, "result": {"answer": 42}}
    assert runner.calls == [
        (
            "raw",
            [
                target,
                "--body",
                '{"limit": 5}',
                "--param",
                "thread_id=abc",
                "--timeout",
                "12.0",
            ],
        )
    ]


async def test_raw_unknown_method_is_gated_and_secret_free():
    """Unknown route is mutating: fail closed with a fixed error, never spawn."""
    from muse_cli_bridge.tui_bridge import APPROVAL_UNAVAILABLE, TuiBridge

    class SpyRunner:
        def __init__(self):
            self.calls: list[tuple[str, list[str]]] = []

        async def run(self, command: str, args: list[str], timeout: float | None = None) -> dict:
            self.calls.append((command, args))
            return {}

    runner = SpyRunner()
    bridge = TuiBridge(cli_runner=runner, gateway_methods=frozenset(SAMPLED_ROUTES))
    secret = "RAW_SECRET_9f3a"
    frame = await bridge.handle(
        {
            "id": 201,
            "method": "raw",
            "params": {
                "method": "not.a.real.method",
                "body": {"token": secret},
                "params": {"cookie": secret},
            },
        }
    )

    assert frame["id"] == 201
    assert "result" not in frame
    assert frame["error"] == APPROVAL_UNAVAILABLE
    assert runner.calls == []
    assert secret not in json.dumps(frame)
    assert secret not in json.dumps(bridge.events)


# --- fix round 1 ---------------------------------------------------------------


LEGACY_COMMANDS = (
    ("new_chat", {}, "session-start"),
    ("session_op", {"op": "rename"}, "session-rename"),
    ("session_op", {"op": "delete"}, "session-delete"),
    ("feed_react", {}, "feed-react"),
    ("idea_exec", {}, "idea-exec"),
    ("task_runs", {}, "task-runs"),
    ("email_thread", {}, "email-thread"),
)


@pytest.mark.parametrize("method,params,expected", LEGACY_COMMANDS)
async def test_legacy_methods_resolve_to_kebab_commands(method, params, expected, tmp_path):
    """Legacy snake_case bridge names must call the real kebab-case CLI."""
    from muse_cli_bridge import tui_bridge as tb

    runner = OkRunner(result={"ok": True})
    workflow, log = _workflow_for(tmp_path)
    bridge = tb.TuiBridge(cli_runner=runner, event_log=log, workflow=workflow)
    first = await bridge.handle({"id": 300, "method": method, "params": params})
    if "approval_id" in first.get("result", {}):
        aid = first["result"]["approval_id"]
        assert await workflow.approve(aid, "approve")
        frame = await bridge.handle(
            {"id": 300, "method": method, "params": {**params, "approval_id": aid}}
        )
    else:
        frame = first

    assert frame == {"id": 300, "result": {"ok": True}}
    assert runner.calls[0][0] == expected


async def test_session_op_drops_routing_op_from_cli_flags():
    """``op`` routes the command but is not forwarded as a CLI flag."""
    from muse_cli_bridge import tui_bridge as tb

    runner = OkRunner(result={"ok": True})
    bridge = tb.TuiBridge(cli_runner=runner)
    await bridge.handle(
        {
            "id": 301,
            "method": "session_op",
            "params": {"op": "pin", "session_id": "s1"},
        }
    )

    assert runner.calls == [("session-pin", ["--session_id=s1"])]


@pytest.mark.parametrize("op", ["", "nope", "drop", None, 1, True])
async def test_session_op_rejects_disallowed_ops(op):
    """Only rename/pin/unpin/archive/unarchive/delete may be routed."""
    from muse_cli_bridge.tui_bridge import UNKNOWN_METHOD, TuiBridge

    runner = OkRunner(result={"ok": True})
    bridge = TuiBridge(cli_runner=runner)
    frame = await bridge.handle(
        {"id": 302, "method": "session_op", "params": {"op": op, "session_id": "s1"}}
    )

    assert "result" not in frame
    assert frame["error"] == UNKNOWN_METHOD
    assert runner.calls == []
    assert ("method.rejected", {}) in bridge.events


@pytest.mark.parametrize(
    "bad_timeout",
    [0, -1, -0.5, "5", None, True, float("nan"), float("inf")],
)
async def test_raw_rejects_invalid_timeout(bad_timeout):
    """raw timeout must be a finite positive number; rejection is fixed+audited."""
    from muse_cli_bridge.tui_bridge import BAD_REQUEST, TuiBridge

    runner = OkRunner(result={"ok": True})
    bridge = TuiBridge(cli_runner=runner, gateway_methods=frozenset(SAMPLED_ROUTES))
    frame = await bridge.handle(
        {
            "id": 400,
            "method": "raw",
            "params": {
                "method": GET_ROUTE,
                "body": {},
                "params": {},
                "timeout": bad_timeout,
            },
        }
    )

    assert "result" not in frame
    assert frame["error"] == BAD_REQUEST
    assert ("raw.rejected", {}) in bridge.events
    assert runner.calls == []


async def test_raw_audits_rejected_param_key():
    """A --param key failing _SAFE_FLAG is dropped but never silently."""
    from muse_cli_bridge import tui_bridge as tb

    runner = OkRunner(result={"ok": True})
    bridge = tb.TuiBridge(cli_runner=runner, gateway_methods=frozenset(SAMPLED_ROUTES))
    target = GET_ROUTE  # read-only route so the call reaches raw()
    frame = await bridge.handle(
        {
            "id": 401,
            "method": "raw",
            "params": {
                "method": target,
                "body": {},
                "params": {"good": "1", "bad key": "x"},
            },
        }
    )

    assert "result" in frame
    assert runner.calls == [
        (
            "raw",
            [
                target,
                "--body",
                "{}",
                "--param",
                "good=1",
                "--timeout",
                str(tb.DEFAULT_RUN_TIMEOUT),
            ],
        )
    ]
    assert ("raw.rejected", {}) in bridge.events


async def test_raw_passes_validated_timeout_to_runner():
    """A raw timeout above the 30s default must not be silently capped."""
    from muse_cli_bridge.tui_bridge import TuiBridge

    seen: dict = {}

    class SlowRunner:
        async def run(self, command, args, timeout=None):
            seen.update(command=command, args=args, timeout=timeout)
            return {"ok": True}

    bridge = TuiBridge(
        cli_runner=SlowRunner(), gateway_methods=frozenset(SAMPLED_ROUTES)
    )
    frame = await bridge.handle(
        {
            "id": 500,
            "method": "raw",
            "params": {"method": GET_ROUTE, "body": {}, "params": {}, "timeout": 120},
        }
    )
    assert "error" not in frame
    assert seen["command"] == "raw" and seen["timeout"] == 120
    assert "--timeout" in seen["args"] and seen["args"][-1] == "120"


async def test_cli_runner_honours_explicit_timeout(monkeypatch):
    """The runner uses the passed timeout, not its 30s default ceiling."""
    from muse_cli_bridge import tui_bridge as tb

    class SlowProc:
        returncode = 0

        async def communicate(self):
            await asyncio.sleep(0.05)
            return b'{"ok": true}', b""

        def kill(self):
            return None

        async def wait(self):
            return 0

    async def fake_exec(*args, **kwargs):
        return SlowProc()

    monkeypatch.setattr(asyncio, "create_subprocess_exec", fake_exec)
    runner = tb.CliRunner(timeout=0.001)
    # A 0.5s explicit timeout comfortably covers a 0.05s child: no silent cap.
    assert await runner.run("sessions", [], timeout=0.5) == {"ok": True}
    # The explicit value still bounds a hung child.
    with pytest.raises(TimeoutError):
        await runner.run("sessions", [], timeout=0.001)


# --- fix wave A: first-boot local handlers + real CLI contract ----------------


async def test_first_boot_methods_are_local_and_never_spawn(monkeypatch):
    """connect/sessions/open/login succeed locally with ZERO subprocess spawn."""
    from muse_cli_bridge.tui_bridge import BOOTSTRAP_LOCAL, DELEGABLE, TuiBridge

    spawned: list[tuple] = []

    def no_spawn(*args, **kwargs):
        spawned.append((args, kwargs))
        raise AssertionError("first-boot methods must never spawn a subprocess")

    monkeypatch.setattr(asyncio, "create_subprocess_exec", no_spawn)

    secret = "BOOTSTRAP_HEALTH_SECRET_DO_NOT_ECHO"

    class BootEngine(FakeEngine):
        async def health(self):
            return Health(status="ok", detail=secret)

        async def sessions(self):
            return [{
                "session_id": "s1",
                "title": "First chat",
                "is_thread": False,
                "pinned": False,
                "archived": False,
                "updated_at_ms": 1,
                "unread": 0,
            }]

    # history is read through the runner; inject one so the local state change
    # still spawns nothing (the exec tripwire below covers all other paths).
    bridge = TuiBridge(engine=BootEngine(), cli_runner=OkRunner(result={"messages": []}))
    assert BOOTSTRAP_LOCAL <= set(ALL_METHODS)
    assert not (BOOTSTRAP_LOCAL & set(DELEGABLE))

    connect = await bridge.handle({"id": 1, "method": "connect", "params": {}})
    sessions = await bridge.handle({"id": 2, "method": "sessions", "params": {}})
    opened = await bridge.handle({"id": 3, "method": "open", "params": {"session_id": "s1"}})
    login = await bridge.handle({"id": 4, "method": "login", "params": {}})

    frames = [connect, sessions, opened, login]
    for frame, rid in zip(frames, range(1, 5), strict=True):
        assert frame["id"] == rid
        assert "error" not in frame
        assert "result" in frame

    assert connect["result"] == {
        "vm_id": "",
        "chat": {"session_id": None, "title": "main chat"},
        "identity": {"name": "fake"},
    }
    assert "detail" not in connect["result"]
    assert sessions["result"]["sessions"][0]["session_id"] == "s1"
    assert opened["result"] == {
        "chat": {"session_id": "s1", "title": "main chat"},
        "messages": [],
    }
    assert bridge._open_session_id == "s1"
    assert {"ok", "authenticated", "sources"} <= set(login["result"])
    assert spawned == []
    # Health detail and anything else secret-bearing never reach a frame.
    assert secret not in json.dumps(frames)
    assert "path" not in json.dumps(login["result"])


async def test_sessions_without_engine_or_method_is_empty():
    """No engine (or an engine without sessions()) yields an empty list, no spawn."""
    from muse_cli_bridge.tui_bridge import TuiBridge

    empty = await TuiBridge().handle({"id": 1, "method": "sessions"})
    assert empty == {"id": 1, "result": {"sessions": []}}

    from_engine = await TuiBridge(engine=FakeEngine()).handle({"id": 2, "method": "sessions"})
    assert from_engine == {"id": 2, "result": {"sessions": []}}


async def test_open_rejects_non_string_session_id():
    from muse_cli_bridge.tui_bridge import BAD_REQUEST, TuiBridge

    bridge = TuiBridge()
    frame = await bridge.handle({"id": 1, "method": "open", "params": {"session_id": 123}})
    assert frame == {"id": 1, "error": BAD_REQUEST}
    assert bridge._open_session_id is None


class _RecordingExec:
    """Fake asyncio.create_subprocess_exec: records argv, returns canned CLI JSON."""

    def __init__(self, payloads: dict[str, str]) -> None:
        self.payloads = payloads
        self.argv: list[tuple[str, ...]] = []

    def install(self, monkeypatch) -> _RecordingExec:
        async def fake_exec(*argv, **kwargs):
            self.argv.append(argv)
            assert "shell" not in kwargs
            assert kwargs.get("stderr") is asyncio.subprocess.DEVNULL
            command = argv[1]
            assert command in self.payloads, f"unexpected CLI command: {command!r}"
            body = self.payloads[command]

            class Proc:
                returncode = 0

                async def communicate(self):
                    return body.encode("utf-8"), b""

            return Proc()

        monkeypatch.setattr(asyncio, "create_subprocess_exec", fake_exec)
        return self

    async def drive(
        self, bridge, method: str, params: dict, workflow=None, rid: int = 900
    ) -> dict:
        """Handle a request, granting a pending approval when one is required."""
        frame = await bridge.handle({"id": rid, "method": method, "params": params})
        if "approval_id" in frame.get("result", {}):
            assert workflow is not None, f"{method} unexpectedly required approval"
            aid = frame["result"]["approval_id"]
            assert await workflow.approve(aid, "approve")
            frame = await bridge.handle(
                {"id": rid, "method": method, "params": {**params, "approval_id": aid}}
            )
        return frame


# (method, params, real CLI command, CLI stdout, expected result, argv flags)
CLI_CONTRACT_CASES = [
    (
        "goals", {}, "goals", '[{"id":"g1","title":"Ship"}]',
        {"goals": [{"id": "g1", "title": "Ship"}]}, (),
    ),
    (
        "feed", {"limit": 5}, "feed", '[{"id":"u1","title":"Daily"}]',
        {"units": [{"id": "u1", "title": "Daily"}]}, ("--limit=5",),
    ),
    (
        "task_runs", {"limit": 2}, "task-runs", '[{"run_id":"r1"}]',
        {"runs": [{"run_id": "r1"}]}, ("--limit=2",),
    ),
    (
        "new_chat", {"title": "Trip"}, "session-start",
        '{"chat":{"session_id":"s1","title":"Trip"}}',
        {"chat": {"session_id": "s1", "title": "Trip"}}, ("--title=Trip",),
    ),
    (
        "session_op", {"op": "delete", "session_id": "s1"}, "session-delete",
        '{"ok":true}', {"ok": True}, ("--session_id=s1",),
    ),
    (
        "download", {"path": "/tmp/x"}, "download",
        '[{"path":"/tmp/x","bytes":3}]',
        {"items": [{"path": "/tmp/x", "bytes": 3}]}, ("--path=/tmp/x",),
    ),
    (
        "voices", {}, "voices", '["v1","v2"]',
        {"voices": ["v1", "v2"]}, (),
    ),
    (
        "wake", {}, "wake", '{"ok":true,"vm_id":"vm1"}',
        {"ok": True, "vm_id": "vm1"}, (),
    ),
]


@pytest.mark.parametrize(
    "method,params,command,payload,expected_result,argv_tail", CLI_CONTRACT_CASES
)
async def test_real_cli_contract_command_and_wrapper(
    monkeypatch,
    tmp_path,
    method,
    params,
    command,
    payload,
    expected_result,
    argv_tail,
):
    """Drive the true exec path: exact argv, real CLI JSON, exact wrapper key."""
    from muse_cli_bridge import tui_bridge as tb

    recorder = _RecordingExec({command: payload}).install(monkeypatch)
    workflow, log = _workflow_for(tmp_path)
    bridge = tb.TuiBridge(workflow=workflow, event_log=log)

    frame = await recorder.drive(bridge, method, params, workflow)

    assert frame == {"id": 900, "result": expected_result}
    assert recorder.argv == [("muse-cli", command, *argv_tail)]


@pytest.mark.parametrize(
    "command,key",
    [
        ("feed", "units"),
        ("goals", "goals"),
        ("ideas", "ideas"),
        ("tasks", "tasks"),
        ("task-runs", "runs"),
        ("history", "messages"),
        ("files", "files"),
        ("email", "threads"),
        ("voices", "voices"),
        ("sessions", "sessions"),
        ("brand-new-command", "items"),
    ],
)
def test_cli_array_wrapper_map(command, key):
    from muse_cli_bridge.tui_bridge import _wrap_cli_array

    payload = [{"id": "x"}]
    assert _wrap_cli_array(command, payload) == {key: payload}


# --- fix wave B: engine-backed send -------------------------------------------


class ChatEngine(FakeEngine):
    """FakeEngine with a recordable chat() stream."""

    def __init__(self, chunks) -> None:
        self.chunks = chunks
        self.requests: list = []

    async def chat(self, request):
        self.requests.append(request)
        for chunk in self.chunks:
            yield chunk


async def test_send_is_local_with_engine_and_never_spawns(monkeypatch):
    from muse_cli_bridge.models import Chunk
    from muse_cli_bridge.tui_bridge import TuiBridge

    spawned: list[tuple] = []

    def no_spawn(*args, **kwargs):
        spawned.append((args, kwargs))
        raise AssertionError("engine-backed send must not spawn a subprocess")

    monkeypatch.setattr(asyncio, "create_subprocess_exec", no_spawn)

    engine = ChatEngine([
        Chunk(kind="text_delta", text="hel"),
        Chunk(kind="text_delta", text="lo"),
        Chunk(kind="ignored", text="noise"),
        Chunk(kind="final", text="", data={"seq": 7}),
    ])
    pushed: list[dict] = []
    bridge = TuiBridge(
        engine=engine,
        cli_runner=OkRunner(result={"messages": []}),
        event_sink=pushed.append,
    )
    await bridge.handle({"id": 1, "method": "open", "params": {"session_id": "s1"}})
    frame = await bridge.handle({"id": 2, "method": "send", "params": {"text": "ping"}})

    assert frame == {"id": 2, "result": {"sent": True, "baseline": 0}}
    assert spawned == []
    assert len(engine.requests) == 1
    request = engine.requests[0]
    assert request.messages == [{"role": "user", "content": "ping"}]
    assert request.session_id == "s1"
    assert request.engine == "fake"

    events = [p["event"] for p in pushed]
    assert events[0] == "message" and events[-1] == "idle"
    assert "thinking" in events and "draft" in events
    assert pushed[0]["data"]["message"]["role"] == "user"
    assert pushed[0]["data"]["message"]["text"] == "ping"
    assert pushed[-2]["data"]["message"]["role"] == "assistant"
    assert pushed[-2]["data"]["message"]["text"] == "hello"
    assert pushed[-2]["data"]["message"]["final"] is True
    assert isinstance(pushed[-2]["data"]["message"]["at_ms"], int)
    assert pushed[-1]["data"]["replied"] is True


async def test_send_delegates_without_engine_as_documented_fallback():
    from muse_cli_bridge.tui_bridge import TuiBridge

    runner = OkRunner(result={"sent": True, "baseline": 1})
    bridge = TuiBridge(cli_runner=runner)
    frame = await bridge.handle({"id": 1, "method": "send", "params": {"text": "ping"}})

    assert frame == {"id": 1, "result": {"sent": True, "baseline": 1}}
    assert runner.calls == [("send", ["--text=ping"])]


async def test_send_carries_local_attachment_paths_without_secret_echo():
    from muse_cli_bridge.models import Chunk
    from muse_cli_bridge.tui_bridge import TuiBridge

    secret = "ATTACHMENT_SECRET_DO_NOT_ECHO"
    engine = ChatEngine([
        Chunk(kind="final", text="ok", data={"token": secret, "seq": 3}),
    ])
    pushed: list[dict] = []
    bridge = TuiBridge(
        engine=engine,
        cli_runner=OkRunner(result={"messages": []}),
        event_sink=pushed.append,
    )
    frame = await bridge.handle({
        "id": 1,
        "method": "send",
        "params": {
            "text": "look at this",
            "attachments": ["/tmp/report.txt", 123, "  /tmp/second.md  "],
        },
    })

    assert frame == {"id": 1, "result": {"sent": True, "baseline": 0}}
    assert secret not in json.dumps(frame)
    assert secret not in json.dumps(pushed)
    request = engine.requests[0]
    assert request.attachments == ("/tmp/report.txt", "/tmp/second.md")
    # TS owns the annotation; the Python prompt must not append it a second time.
    assert request.messages[0]["content"] == "look at this"


async def test_send_rejects_missing_text_before_calling_engine():
    from muse_cli_bridge.tui_bridge import BAD_REQUEST, TuiBridge

    engine = ChatEngine([])
    bridge = TuiBridge(engine=engine)
    frame = await bridge.handle({"id": 1, "method": "send", "params": {}})
    assert frame == {"id": 1, "error": BAD_REQUEST}
    assert engine.requests == []


def test_palette_methods_match_bridge_methods():
    """Review Focus: the TUI palette's METHODS must equal tui_bridge.METHODS.

    This keeps the `/` + Ctrl+K palette honest — it can only offer methods the
    Python bridge actually answers. The check is offline: it reads the TS source
    as text and compares sets, so no Bun/node runtime is needed.
    """
    from muse_cli_bridge import tui_bridge

    ts_path = Path(__file__).resolve().parents[1] / "muse-tui/src/methods.ts"
    text = ts_path.read_text(encoding="utf-8")
    match = re.search(r"export const METHODS[^=]*=\s*\[(.*?)\]", text, re.S)
    assert match, "methods.ts must export a METHODS array"
    ts_methods = re.findall(r'"([^"]+)"', match.group(1))
    assert ts_methods, "METHODS array is empty or uses unexpected quoting"
    expected = set(tui_bridge.METHODS)
    actual = set(ts_methods)
    assert actual == expected, (
        f"palette/bridge method mismatch: missing={sorted(expected - actual)} "
        f"extra={sorted(actual - expected)}"
    )
    assert len(ts_methods) == len(expected), "METHODS contains duplicates"


def test_history_uses_thread_flag_for_side_chats():
    """Side-chat replies must be fetched with --thread, not --session_id."""
    from muse_cli_bridge.tui_bridge import TuiBridge

    class Runner:
        def __init__(self):
            self.calls = []

        async def run(self, command, args):
            self.calls.append((command, args))
            return {"messages": []}

    runner = Runner()
    bridge = TuiBridge(cli_runner=runner)
    import asyncio

    asyncio.run(bridge._history_messages("thread-123", 20))
    assert runner.calls == [("history", ["--thread=thread-123", "--limit=20"])]
