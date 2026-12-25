"""Offline tests for the append-only event log and plan/grill/goal workflow.

No real gateway, cookie jar, subprocess or home directory is touched: the log
lives under ``tmp_path`` and the engine is a fake yielding scripted chunks.
"""

from __future__ import annotations

import asyncio
import stat
import subprocess
import time
from concurrent.futures import ThreadPoolExecutor
from pathlib import Path

import pytest
from muse_cli_bridge.models import ChatRequest, Chunk, Health
from muse_cli_bridge.workflow import (
    APPROVAL_POLICY,
    DEFAULT_EVENT_LOG_PATH,
    DEFAULT_MEMORY_DIR,
    MAX_PAYLOAD_BYTES,
    NO_TEXT_REPLY,
    EventLog,
    PayloadTooLarge,
    Workflow,
    sanitize,
)

SECRET = "LEAK_ME_cookie_token_secret_9f3a"


class FakeEngine:
    """NoiseEngine stand-in: records requests and replays scripted chunks."""

    name = "fake"

    def __init__(self, chunks: list[Chunk] | None = None) -> None:
        self._chunks = (
            chunks if chunks is not None else [Chunk(kind="final", text="reply")]
        )
        self.requests: list[ChatRequest] = []
        self.closed = False

    def capabilities(self) -> frozenset[str]:
        return frozenset({"chat", "goals"})

    async def health(self) -> Health:
        return Health(status="ok", detail="")

    def chat(self, req: ChatRequest):
        self.requests.append(req)
        chunks = list(self._chunks)

        async def gen():
            for chunk in chunks:
                yield chunk

        return gen()

    async def close(self) -> None:
        self.closed = True


def _log(tmp_path: Path) -> EventLog:
    return EventLog(tmp_path / "events.jsonl")


def test_default_log_path_is_under_xdg_config() -> None:
    assert DEFAULT_EVENT_LOG_PATH == Path.home() / ".config/muse-cli-bridge/events.jsonl"


# --- EventLog ----------------------------------------------------------------


def test_append_assigns_monotonic_seq_and_replay_is_ordered(tmp_path: Path) -> None:
    log = _log(tmp_path)
    e1 = log.append("plan.requested")
    e2 = log.append("plan.completed", session="s1", payload={"n": 2})
    e3 = log.append("goal.created", session="s2")

    assert [e["seq"] for e in (e1, e2, e3)] == [1, 2, 3]
    assert log.replay() == [e1, e2, e3]
    assert log.replay(after_seq=1) == [e2, e3]
    assert log.replay(session="s1") == [e2]
    assert log.replay(session="s1", after_seq=2) == []


def test_append_stamps_a_wall_clock_ts(tmp_path: Path) -> None:
    log = _log(tmp_path)
    before = time.time()
    event = log.append("plan.requested", payload={"n": 1})
    after = time.time()
    assert isinstance(event["ts"], (int, float))
    assert before <= event["ts"] <= after
    # The stamp is persisted, not just returned, so replay can render it.
    assert log.replay()[0]["ts"] == event["ts"]


def test_new_instance_resumes_seq_from_disk(tmp_path: Path) -> None:
    path = tmp_path / "events.jsonl"
    EventLog(path).append("one")
    EventLog(path).append("two")
    assert [e["seq"] for e in EventLog(path).replay()] == [1, 2]


def test_event_file_is_mode_0600(tmp_path: Path) -> None:
    path = tmp_path / "events.jsonl"
    log = EventLog(path)
    log.append("first")
    assert stat.S_IMODE(path.stat().st_mode) == 0o600

    # A pre-existing loose file is tightened rather than trusted.
    path.chmod(0o644)
    log.append("second")
    assert stat.S_IMODE(path.stat().st_mode) == 0o600


def test_payload_drops_secret_keys_recursively(tmp_path: Path) -> None:
    path = tmp_path / "events.jsonl"
    log = EventLog(path)
    event = log.append(
        "probe",
        payload={
            "cookie": SECRET,
            "token": SECRET,
            "api_key": SECRET,
            "mySecretValue": SECRET,
            "safe": 1,
            "nested": {"secret": SECRET, "keep": "yes"},
            "items": [{"token": SECRET, "id": 7}],
        },
    )
    assert event["payload"] == {
        "safe": 1,
        "nested": {"keep": "yes"},
        "items": [{"id": 7}],
    }
    text = path.read_text(encoding="utf-8")
    assert SECRET not in text
    assert "cookie" not in text and "token" not in text


def test_replay_skips_malformed_lines_and_missing_file(tmp_path: Path) -> None:
    path = tmp_path / "events.jsonl"
    assert EventLog(path).replay() == []
    path.write_text("{bad json}\n", encoding="utf-8")
    path.chmod(0o600)
    assert EventLog(path).replay() == []


# --- Workflow ----------------------------------------------------------------


async def test_plan_collects_chunks_and_emits_events(tmp_path: Path) -> None:
    engine = FakeEngine(
        [
            Chunk(kind="text_delta", text="Hel"),
            Chunk(kind="text_delta", text="lo"),
            Chunk(kind="final", text="Hello"),  # must not be double-counted
        ]
    )
    log = _log(tmp_path)
    workflow = Workflow(engine, log)

    out = await workflow.plan("make a plan")

    assert out == "Hello"
    assert len(engine.requests) == 1
    assert any("make a plan" in m.get("content", "") for m in engine.requests[0].messages)
    assert [e["kind"] for e in log.replay()] == ["plan.requested", "plan.completed"]


async def test_grill_collects_chunks_and_emits_events(tmp_path: Path) -> None:
    engine = FakeEngine([Chunk(kind="final", text="grilled")])
    log = _log(tmp_path)
    workflow = Workflow(engine, log)

    out = await workflow.grill("a plan")

    assert out == "grilled"
    assert any("a plan" in m.get("content", "") for m in engine.requests[0].messages)
    assert [e["kind"] for e in log.replay()] == ["grill.requested", "grill.completed"]


async def test_goal_returns_dict_and_emits_events(tmp_path: Path) -> None:
    engine = FakeEngine([Chunk(kind="final", text="a concrete goal")])
    log = _log(tmp_path)
    workflow = Workflow(engine, log)

    result = await workflow.goal("ship it")

    assert result["title"] == "ship it"
    assert result["reply"] == "a concrete goal"
    assert any("ship it" in m.get("content", "") for m in engine.requests[0].messages)
    assert [e["kind"] for e in log.replay()] == ["goal.requested", "goal.completed"]


async def test_status_summarises_log_without_secrets(tmp_path: Path) -> None:
    workflow = Workflow(FakeEngine(), _log(tmp_path), workdir=tmp_path)
    assert await workflow.status() == {
        "events": 0,
        "last_seq": 0,
        "workdir": str(tmp_path),
    }
    await workflow.plan("p")
    status = await workflow.status()
    assert status["events"] == 2
    assert status["last_seq"] == 2
    assert SECRET not in str(status)


async def test_workdir_reaches_chat_request(tmp_path: Path) -> None:
    engine = FakeEngine()
    workflow = Workflow(engine, _log(tmp_path), workdir=tmp_path)
    await workflow.plan("p")
    assert engine.requests[0].workspace == str(tmp_path)


async def test_prompt_text_never_lands_in_event_log(tmp_path: Path) -> None:
    path = tmp_path / "events.jsonl"
    workflow = Workflow(FakeEngine(), EventLog(path))
    await workflow.plan(f"do the thing with {SECRET}")
    assert SECRET not in path.read_text(encoding="utf-8")


# --- bridge wiring: hidden local handlers, no subprocess ---------------------


async def test_bridge_workflow_methods_are_local_and_advertised(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    from muse_cli_bridge import tui_bridge as tb

    log = EventLog(tmp_path / "events.jsonl")
    workflow = Workflow(FakeEngine(), log)
    bridge = tb.TuiBridge(event_log=log, workflow=workflow)

    for name in ("event_log", "replay", "plan", "grill", "goal"):
        assert name in tb.METHODS
        assert name in tb.DELEGABLE
        assert name in tb.CliRunner().allowlist

    init = await bridge.handle({"id": 1, "method": "initialize"})
    assert {"event_log", "replay", "plan", "grill", "goal"} <= set(
        init["result"]["methods"]
    )

    def no_spawn(*args, **kwargs):
        raise AssertionError("workflow methods must not spawn a subprocess")

    monkeypatch.setattr(asyncio, "create_subprocess_exec", no_spawn)

    frame = await bridge.handle(
        {"id": 2, "method": "event_log", "params": {"kind": "probe", "payload": {"safe": 1}}}
    )
    assert frame["result"]["kind"] == "probe"
    assert frame["result"]["seq"] == 1

    frame = await bridge.handle({"id": 3, "method": "replay", "params": {}})
    assert frame["result"]["events"][0]["kind"] == "probe"

    frame = await bridge.handle({"id": 4, "method": "plan", "params": {"prompt": "p"}})
    assert frame["result"]["plan"] == "reply"

    frame = await bridge.handle({"id": 5, "method": "grill", "params": {"plan_text": "p"}})
    assert frame["result"]["grill"] == "reply"

    frame = await bridge.handle({"id": 6, "method": "goal", "params": {"title": "t"}})
    assert frame["result"]["title"] == "t"
    assert "error" not in frame


async def test_bridge_goal_falls_back_to_cli_without_a_workflow(tmp_path: Path) -> None:
    """Legacy CLI ``goal`` delegation survives when no engine is configured."""
    from muse_cli_bridge import tui_bridge as tb

    class OkRunner:
        def __init__(self) -> None:
            self.calls: list[tuple[str, list[str]]] = []

        async def run(self, command: str, args: list[str], timeout: float | None = None) -> dict:
            self.calls.append((command, args))
            return {"ok": True}

    runner = OkRunner()
    bridge = tb.TuiBridge(cli_runner=runner, event_log=EventLog(tmp_path / "events.jsonl"))
    frame = await bridge.handle({"id": 7, "method": "goal", "params": {"title": "t"}})

    assert frame == {"id": 7, "result": {"ok": True}}
    assert runner.calls == [("goal", ["--title=t"])]


async def test_bridge_workflow_rejects_bad_params_without_secrets(tmp_path: Path) -> None:
    from muse_cli_bridge import tui_bridge as tb

    bridge = tb.TuiBridge(
        event_log=EventLog(tmp_path / "events.jsonl"),
        workflow=Workflow(FakeEngine(), EventLog(tmp_path / "events.jsonl")),
    )
    frame = await bridge.handle({"id": 8, "method": "plan", "params": {"prompt": 42}})
    assert "result" not in frame
    assert SECRET not in str(frame)


# --- fix round 1 ---------------------------------------------------------------


def test_two_log_instances_do_not_collide_on_seq(tmp_path: Path) -> None:
    """Each instance must re-scan under the lock, not use a cached seq."""
    path = tmp_path / "events.jsonl"
    a, b = EventLog(path), EventLog(path)
    events = [a.append("a"), b.append("b"), a.append("c"), b.append("d")]
    assert [e["seq"] for e in events] == [1, 2, 3, 4]
    assert [e["seq"] for e in EventLog(path).replay()] == [1, 2, 3, 4]


def test_concurrent_appends_get_unique_monotonic_seq(tmp_path: Path) -> None:
    """flock must serialise concurrent writers, even across instances."""
    path = tmp_path / "events.jsonl"
    logs = [EventLog(path) for _ in range(4)]

    def append(index: int) -> dict:
        return logs[index % len(logs)].append("concurrent")

    with ThreadPoolExecutor(max_workers=8) as pool:
        events = list(pool.map(append, range(24)))

    assert sorted(e["seq"] for e in events) == list(range(1, 25))
    assert len({e["seq"] for e in events}) == 24


@pytest.mark.parametrize(
    "key",
    [
        "cookie", "token", "secret", "password", "authorization",
        "credential", "bearer", "private", "key", "api_key", "apikey",
        "X-API-Key", "mySecretValue", "access_token", "stderr",
    ],
)
def test_shared_sanitizer_drops_secret_keys(key: str) -> None:
    assert sanitize({key: "secret-value"}) == {}
    assert sanitize({"nested": [{key: "secret-value"}]}) == {"nested": [{}]}


@pytest.mark.parametrize(
    "key", ["monkey", "keyboard", "tokenize", "title", "note", "session_id", "safe"]
)
def test_shared_sanitizer_keeps_benign_keys(key: str) -> None:
    value = {key: "ok"}
    assert sanitize(value) == value


def test_bridge_and_log_use_the_same_sanitizer() -> None:
    from muse_cli_bridge import tui_bridge as tb

    assert tb._sanitize is sanitize  # one shared function, not two copies
    payload = {
        "api_key": "drop", "secret": "drop", "monkey": "keep",
        "keyboard": "keep", "tokenize": "keep",
    }
    assert tb._sanitize(payload) == {"monkey": "keep", "keyboard": "keep", "tokenize": "keep"}


def test_oversized_payload_raises_fixed_error_without_writing(tmp_path: Path) -> None:
    path = tmp_path / "events.jsonl"
    log = EventLog(path)
    with pytest.raises(PayloadTooLarge):
        log.append("probe", payload={"blob": "x" * (MAX_PAYLOAD_BYTES + 1)})
    assert not path.exists()


async def test_bridge_oversized_event_returns_fixed_error(tmp_path: Path) -> None:
    from muse_cli_bridge import tui_bridge as tb

    bridge = tb.TuiBridge(event_log=EventLog(tmp_path / "events.jsonl"))
    frame = await bridge.handle(
        {
            "id": 90,
            "method": "event_log",
            "params": {"kind": "probe", "payload": {"blob": "x" * (MAX_PAYLOAD_BYTES + 1)}},
        }
    )
    assert "result" not in frame
    assert frame["error"] == tb.EVENT_TOO_LARGE
    assert "blob" not in str(frame)


def test_local_methods_advertise_workflow_names() -> None:
    from muse_cli_bridge import tui_bridge as tb

    assert {"initialize", "ping", "shutdown"} <= tb.LOCAL_METHODS
    assert set(tb.WORKFLOW_METHODS) <= tb.LOCAL_METHODS


async def test_no_text_chunks_return_explicit_error(tmp_path: Path) -> None:
    """error/tool_call/usage only must not silently become an empty string."""
    chunks = [
        Chunk(kind="error", data={"error": "upstream failed"}),
        Chunk(kind="tool_call", data={"name": "search"}),
        Chunk(kind="usage", data={"tokens": 3}),
    ]
    log = _log(tmp_path)
    workflow = Workflow(FakeEngine(chunks), log)

    plan = await workflow.plan("p")
    assert plan == NO_TEXT_REPLY
    assert plan != ""

    goal = await workflow.goal("t")
    assert goal["status"] == "error"
    assert goal["reply"] == NO_TEXT_REPLY

    kinds = [e["kind"] for e in log.replay()]
    assert "plan.failed" in kinds and "plan.completed" not in kinds
    assert "goal.failed" in kinds and "goal.completed" not in kinds


# --- task 5: approvals, background agents, worktrees and memory ---------------


def test_default_approval_policy_is_on_request() -> None:
    assert APPROVAL_POLICY == "on-request"


def test_default_memory_dir_is_under_xdg_config() -> None:
    assert DEFAULT_MEMORY_DIR == Path.home() / ".config/muse-cli-bridge/memory"


# --- approvals ---------------------------------------------------------------


def test_request_approval_returns_id_and_never_logs_detail(tmp_path: Path) -> None:
    path = tmp_path / "events.jsonl"
    workflow = Workflow(FakeEngine(), EventLog(path))
    secret = "APPROVAL_DETAIL_SECRET_9f3a"

    approval_id = workflow.request_approval("bridge:raw", secret)

    assert isinstance(approval_id, str) and approval_id
    assert workflow.approval_status(approval_id) == "pending"
    text = path.read_text(encoding="utf-8")
    assert secret not in text
    assert "detail" not in text


async def test_approve_and_deny_transitions(tmp_path: Path) -> None:
    workflow = Workflow(FakeEngine(), _log(tmp_path))

    aid = workflow.request_approval("bridge:raw", "post to gateway")
    assert workflow.approval_status(aid) == "pending"
    result = await workflow.approve(aid, "approve")
    assert result["status"] == "approved"
    assert result["approval_id"] == aid
    assert workflow.approval_status(aid, "bridge:raw") == "approved"
    # deciding twice is idempotent, never flips an existing decision
    assert (await workflow.approve(aid, "deny"))["status"] == "approved"

    bid = workflow.request_approval("bridge:download", "fetch a file")
    assert (await workflow.approve(bid, "deny"))["status"] == "denied"
    assert workflow.approval_status(bid) == "denied"

    # unknown id, action mismatch and invalid decisions are all safe
    assert (await workflow.approve("missing", "approve"))["status"] == "unknown"
    assert workflow.approval_status(aid, "other:action") == "mismatch"
    with pytest.raises(ValueError):
        await workflow.approve(bid, "maybe")


async def test_approve_rejects_bad_types(tmp_path: Path) -> None:
    workflow = Workflow(FakeEngine(), _log(tmp_path))
    with pytest.raises(ValueError):
        workflow.request_approval(42, "x")  # type: ignore[arg-type]
    with pytest.raises(ValueError):
        await workflow.approve("a", 7)  # type: ignore[arg-type]


# --- background agents -------------------------------------------------------


async def test_background_agent_completes_and_reports_status(tmp_path: Path) -> None:
    workflow = Workflow(FakeEngine(), _log(tmp_path))
    agent_id = await workflow.background("s1", "do the work")
    assert isinstance(agent_id, str) and agent_id

    for _ in range(20):
        if workflow.agent_status(agent_id)["status"] != "running":
            break
        await asyncio.sleep(0)

    status = workflow.agent_status(agent_id)
    assert status["status"] == "completed"
    assert status["agent_id"] == agent_id
    assert workflow.agent_status("missing")["status"] == "unknown"


async def test_background_agent_cancel(tmp_path: Path) -> None:
    started = asyncio.Event()
    release = asyncio.Event()

    class BlockingEngine(FakeEngine):
        def chat(self, req: ChatRequest):
            async def gen():
                started.set()
                await release.wait()
                yield Chunk(kind="final", text="late")

            return gen()

    workflow = Workflow(BlockingEngine(), _log(tmp_path))
    agent_id = await workflow.background("s2", "long task")
    assert workflow.agent_status(agent_id)["status"] == "running"
    await started.wait()

    assert await workflow.cancel_agent(agent_id) is True
    assert workflow.agent_status(agent_id)["status"] == "cancelled"
    # a second cancel on a finished task is a safe no-op
    assert await workflow.cancel_agent(agent_id) is False
    assert await workflow.cancel_agent("missing") is False
    release.set()


async def test_background_rejects_bad_params(tmp_path: Path) -> None:
    workflow = Workflow(FakeEngine(), _log(tmp_path))
    with pytest.raises(ValueError):
        await workflow.background("s", 5)  # type: ignore[arg-type]


# --- memory ------------------------------------------------------------------


async def test_memory_round_trip_is_private_and_isolated(tmp_path: Path) -> None:
    memdir = tmp_path / "memory"
    workflow = Workflow(FakeEngine(), _log(tmp_path), memory_dir=memdir)

    await workflow.remember("session-1", "remember this")
    assert await workflow.recall("session-1") == "remember this"
    # a different session never sees another session's memory
    assert await workflow.recall("session-2") == ""

    files = list(memdir.iterdir())
    assert len(files) == 1
    assert stat.S_IMODE(files[0].stat().st_mode) == 0o600

    await workflow.remember("session-1", "and this")
    assert await workflow.recall("session-1") == "remember this\nand this"


async def test_memory_rejects_bad_params_and_path_traversal(tmp_path: Path) -> None:
    memdir = tmp_path / "memory"
    workflow = Workflow(FakeEngine(), _log(tmp_path), memory_dir=memdir)

    with pytest.raises(ValueError):
        await workflow.remember("s", None)  # type: ignore[arg-type]
    with pytest.raises(ValueError):
        await workflow.recall(None)  # type: ignore[arg-type]

    # a traversal-shaped session id stays inside the memory directory
    await workflow.remember("../../etc/passwd", "safe")
    for path in memdir.iterdir():
        assert path.parent == memdir


# --- worktrees ---------------------------------------------------------------


def _init_repo(path: Path) -> None:
    path.mkdir(parents=True, exist_ok=True)
    subprocess.run(["git", "init", "-q", str(path)], check=True)
    subprocess.run(["git", "-C", str(path), "config", "user.email", "a@b.c"], check=True)
    subprocess.run(["git", "-C", str(path), "config", "user.name", "tester"], check=True)
    (path / "README.md").write_text("init\n", encoding="utf-8")
    subprocess.run(["git", "-C", str(path), "add", "."], check=True)
    subprocess.run(["git", "-C", str(path), "commit", "-qm", "init"], check=True)


def test_worktree_is_created_inside_the_workdir(tmp_path: Path) -> None:
    repo = tmp_path / "repo"
    _init_repo(repo)
    workflow = Workflow(FakeEngine(), _log(tmp_path), workdir=repo)

    path = workflow.worktree("feature-x")

    assert path.exists()
    assert path.is_dir()
    assert path.is_relative_to(repo)
    listing = subprocess.run(
        ["git", "-C", str(repo), "worktree", "list"],
        check=True,
        capture_output=True,
        text=True,
    ).stdout
    assert str(path) in listing


def test_worktree_rejects_bad_names_and_missing_workdir(tmp_path: Path) -> None:
    repo = tmp_path / "repo"
    _init_repo(repo)
    workflow = Workflow(FakeEngine(), _log(tmp_path), workdir=repo)

    for bad in ("", "../escape", "a/b", "with space", None):
        with pytest.raises(ValueError):
            workflow.worktree(bad)  # type: ignore[arg-type]
    with pytest.raises(ValueError):
        Workflow(FakeEngine(), _log(tmp_path)).worktree("name")


# --- bridge wiring: task 5 local handlers + approval gate --------------------


async def test_bridge_task5_methods_are_local_and_advertised(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    from muse_cli_bridge import tui_bridge as tb

    names = (
        "request_approval", "approve", "background", "cancel_agent",
        "remember", "recall", "worktree",
    )
    for name in names:
        assert name in tb.METHODS
        assert name in tb.DELEGABLE
        assert name in tb.LOCAL_METHODS
        assert name in tb.CliRunner().allowlist

    workflow = Workflow(
        FakeEngine(), _log(tmp_path), workdir=tmp_path, memory_dir=tmp_path / "memory"
    )
    bridge = tb.TuiBridge(event_log=_log(tmp_path), workflow=workflow)

    init = await bridge.handle({"id": 1, "method": "initialize"})
    assert set(names) <= set(init["result"]["methods"])

    def no_spawn(*args, **kwargs):
        raise AssertionError("task 5 methods must not spawn a subprocess")

    monkeypatch.setattr(asyncio, "create_subprocess_exec", no_spawn)

    frame = await bridge.handle(
        {"id": 2, "method": "request_approval", "params": {"action": "x", "detail": "y"}}
    )
    aid = frame["result"]["approval_id"]
    assert frame["result"]["status"] == "pending"

    frame = await bridge.handle(
        {"id": 3, "method": "approve", "params": {"approval_id": aid, "decision": "approve"}}
    )
    assert frame["result"]["status"] == "approved"

    frame = await bridge.handle(
        {"id": 4, "method": "remember", "params": {"session": "s", "text": "hello"}}
    )
    assert frame["result"]["ok"] is True
    frame = await bridge.handle({"id": 5, "method": "recall", "params": {"session": "s"}})
    assert frame["result"]["text"] == "hello"

    frame = await bridge.handle(
        {"id": 6, "method": "background", "params": {"session": "s", "prompt": "p"}}
    )
    agent_id = frame["result"]["agent_id"]
    frame = await bridge.handle(
        {"id": 7, "method": "cancel_agent", "params": {"agent_id": agent_id}}
    )
    assert frame["result"]["cancelled"] is True


async def test_mutating_raw_requires_approval(tmp_path: Path) -> None:
    """Review focus: a non-GET raw stays pending and never executes until approved."""
    from muse_cli_bridge import tui_bridge as tb

    class SpyRunner:
        def __init__(self) -> None:
            self.calls: list[tuple[str, list[str]]] = []

        async def run(self, command: str, args: list[str], timeout: float | None = None) -> dict:
            self.calls.append((command, args))
            return {"ok": True}

    runner = SpyRunner()
    workflow = Workflow(FakeEngine(), _log(tmp_path), workdir=tmp_path)
    bridge = tb.TuiBridge(
        cli_runner=runner,
        gateway_methods=frozenset(tb.GATEWAY_METHODS),
        workflow=workflow,
    )
    target = sorted(tb.GATEWAY_METHODS)[0]
    secret = "MUTATING_RAW_SECRET_9f3a"

    def call(rid: int, **extra) -> dict:
        params = {"method": target, "body": {"token": secret}, "http_method": "POST"}
        params.update(extra)
        return {"id": rid, "method": "raw", "params": params}

    # First call creates a pending approval and does not touch the runner.
    frame = await bridge.handle(call(1))
    assert "result" in frame
    assert frame["result"]["status"] == "pending"
    aid = frame["result"]["approval_id"]
    assert runner.calls == []
    assert secret not in str(frame)

    # Deny keeps it pending forever: still no execution.
    assert (await workflow.approve(aid, "deny"))["status"] == "denied"
    frame = await bridge.handle(call(2, approval_id=aid))
    assert frame["result"]["status"] == "denied"
    assert runner.calls == []

    # A fresh approval that is granted allows execution on the retry.
    frame = await bridge.handle(call(3))
    aid2 = frame["result"]["approval_id"]
    assert runner.calls == []
    assert (await workflow.approve(aid2, "approve"))["status"] == "approved"
    frame = await bridge.handle(call(4, approval_id=aid2))
    assert "result" in frame and frame["result"].get("ok") is True
    assert len(runner.calls) == 1
    assert secret not in str(frame)


async def test_get_raw_does_not_require_approval(tmp_path: Path) -> None:
    from muse_cli_bridge import tui_bridge as tb

    class SpyRunner:
        def __init__(self) -> None:
            self.calls: list[tuple[str, list[str]]] = []

        async def run(self, command: str, args: list[str], timeout: float | None = None) -> dict:
            self.calls.append((command, args))
            return {"ok": True}

    runner = SpyRunner()
    workflow = Workflow(FakeEngine(), _log(tmp_path), workdir=tmp_path)
    bridge = tb.TuiBridge(
        cli_runner=runner,
        gateway_methods=frozenset(tb.GATEWAY_METHODS),
        workflow=workflow,
    )
    target = "vault.luks_status"  # known GET route in the vendored table
    assert target in tb.GATEWAY_METHODS
    frame = await bridge.handle(
        {"id": 1, "method": "raw", "params": {"method": target, "body": {}}}
    )
    assert "result" in frame and frame["result"].get("ok") is True
    assert len(runner.calls) == 1


async def test_mutating_cli_methods_require_approval(tmp_path: Path) -> None:
    from muse_cli_bridge import tui_bridge as tb

    class SpyRunner:
        def __init__(self) -> None:
            self.calls: list[tuple[str, list[str]]] = []

        async def run(self, command: str, args: list[str], timeout: float | None = None) -> dict:
            self.calls.append((command, args))
            return {"ok": True}

    runner = SpyRunner()
    workflow = Workflow(FakeEngine(), _log(tmp_path), workdir=tmp_path)
    bridge = tb.TuiBridge(cli_runner=runner, workflow=workflow)

    for rid, method in enumerate(
        ("idea_exec", "task_run", "session_delete", "download"), start=1
    ):
        frame = await bridge.handle({"id": rid, "method": method, "params": {}})
        assert frame["result"]["status"] == "pending"
    # session_op with op=delete is the same mutating session-delete command.
    frame = await bridge.handle(
        {"id": 5, "method": "session_op", "params": {"op": "delete"}}
    )
    assert frame["result"]["status"] == "pending"
    # A non-deleting session_op is not gated and delegates normally.
    frame = await bridge.handle(
        {"id": 6, "method": "session_op", "params": {"op": "pin"}}
    )
    assert frame["result"].get("ok") is True
    assert len(runner.calls) == 1
    assert runner.calls[0][0] == "session-pin"


# --- fix round 1 --------------------------------------------------------------


GET_ROUTE = "vault.luks_status"          # vendored route table: http=GET
POST_ROUTE = "rv_migration.enable_export"  # vendored route table: http=POST
UNKNOWN_ROUTE = "not.a.registered.route"


class NoSpawnRunner:
    """Runner that fails the test if the approval gate lets anything through."""

    def __init__(self) -> None:
        self.calls: list[tuple[str, list[str]]] = []

    async def run(self, command: str, args: list[str], timeout: float | None = None) -> dict:
        self.calls.append((command, args))
        return {"ok": True}


async def test_mutating_methods_fail_closed_without_workflow(tmp_path: Path) -> None:
    """Finding 1: no engine/workflow must never delegate a mutating action."""
    from muse_cli_bridge import tui_bridge as tb

    runner = NoSpawnRunner()
    bridge = tb.TuiBridge(
        cli_runner=runner,
        gateway_methods=frozenset({GET_ROUTE, POST_ROUTE, UNKNOWN_ROUTE}),
    )

    frames = []
    for rid, method in enumerate(
        ("idea_exec", "task_run", "session_delete", "download"), start=1
    ):
        frames.append(await bridge.handle({"id": rid, "method": method, "params": {}}))
    frames.append(
        await bridge.handle({"id": 5, "method": "session_op", "params": {"op": "delete"}})
    )
    frames.append(
        await bridge.handle(
            {
                "id": 6,
                "method": "raw",
                "params": {"method": POST_ROUTE, "body": {}, "http_method": "POST"},
            }
        )
    )
    frames.append(
        await bridge.handle(
            {"id": 7, "method": "raw", "params": {"method": UNKNOWN_ROUTE, "body": {}}}
        )
    )

    for frame in frames:
        assert "result" not in frame
        assert frame["error"] == tb.APPROVAL_UNAVAILABLE
    assert runner.calls == []

    # A non-mutating method is still allowed to delegate normally.
    ok = await bridge.handle({"id": 8, "method": "voices", "params": {}})
    assert "result" in ok
    assert len(runner.calls) == 1


async def test_raw_mutability_comes_from_route_table(tmp_path: Path) -> None:
    """Finding 2: route-table HTTP verb decides mutability, not the frame's verb."""
    from muse_cli_bridge import tui_bridge as tb

    runner = NoSpawnRunner()
    workflow = Workflow(FakeEngine(), _log(tmp_path), workdir=tmp_path)
    bridge = tb.TuiBridge(
        cli_runner=runner,
        gateway_methods=frozenset({GET_ROUTE, POST_ROUTE, UNKNOWN_ROUTE}),
        workflow=workflow,
    )

    async def raw(rid: int, method: str, **extra) -> dict:
        params = {"method": method, "body": {}}
        params.update(extra)
        return await bridge.handle({"id": rid, "method": "raw", "params": params})

    # Explicit caller verb is honoured (POST can never be downgraded).
    assert (await raw(1, POST_ROUTE, http_method="POST"))["result"]["status"] == "pending"
    # No verb at all: known POST route is still mutating.
    assert (await raw(2, POST_ROUTE))["result"]["status"] == "pending"
    # No verb, unknown route: fail closed as mutating.
    assert (await raw(3, UNKNOWN_ROUTE))["result"]["status"] == "pending"
    # No verb, known GET route: safe, delegates immediately.
    get_frame = await raw(4, GET_ROUTE)
    assert "result" in get_frame and get_frame["result"].get("ok") is True

    assert len(runner.calls) == 1
    assert runner.calls[0][0] == "raw"


async def test_raw_caller_verb_cannot_downgrade(tmp_path: Path) -> None:
    """Finding 2: a self-declared GET on a mutating route must still be gated."""
    from muse_cli_bridge import tui_bridge as tb

    runner = NoSpawnRunner()
    workflow = Workflow(FakeEngine(), _log(tmp_path), workdir=tmp_path)
    bridge = tb.TuiBridge(
        cli_runner=runner,
        gateway_methods=frozenset({GET_ROUTE, POST_ROUTE}),
        workflow=workflow,
    )
    for rid, verb in enumerate(("GET", "get", "HEAD"), start=1):
        frame = await bridge.handle(
            {
                "id": rid,
                "method": "raw",
                "params": {
                    "method": POST_ROUTE,
                    "body": {},
                    "http_method": verb,
                },
            }
        )
        assert frame["result"]["status"] == "pending"
    assert runner.calls == []


async def test_approval_is_bound_to_request_params(tmp_path: Path) -> None:
    """Finding 3: a grant for one request must not unlock a different request."""
    from muse_cli_bridge import tui_bridge as tb

    runner = NoSpawnRunner()
    workflow = Workflow(FakeEngine(), _log(tmp_path), workdir=tmp_path)
    bridge = tb.TuiBridge(cli_runner=runner, workflow=workflow)

    def call(rid: int, doc_id: int, approval_id: str | None = None) -> dict:
        params: dict[str, object] = {"doc": doc_id}
        if approval_id is not None:
            params["approval_id"] = approval_id
        return {"id": rid, "method": "download", "params": params}

    first = await bridge.handle(call(1, 10))
    aid1 = first["result"]["approval_id"]
    fp1 = workflow.approval_fingerprint(aid1)
    assert len(fp1) == 64
    assert fp1[:12] in first["result"]["action"]
    assert workflow.approval_status(aid1) == "pending"

    assert (await workflow.approve(aid1, "approve"))["status"] == "approved"

    # Same approval id, different params: a brand-new pending id, no execution.
    replay = await bridge.handle(call(2, 99, aid1))
    aid2 = replay["result"]["approval_id"]
    assert replay["result"]["status"] == "pending"
    assert aid2 != aid1
    assert workflow.approval_status(aid2) == "pending"
    assert workflow.approval_fingerprint(aid2) != fp1
    assert runner.calls == []

    # The original request still works under its original grant.
    ok = await bridge.handle(call(3, 10, aid1))
    assert "result" in ok and ok["result"].get("ok") is True
    assert len(runner.calls) == 1


async def test_approve_logs_decision_only_once(tmp_path: Path) -> None:
    """Minor: re-deciding an already-decided id leaves a single audit entry."""
    path = tmp_path / "events.jsonl"
    workflow = Workflow(FakeEngine(), EventLog(path))
    aid = workflow.request_approval("probe", "detail")

    assert (await workflow.approve(aid, "approve"))["status"] == "approved"
    assert (await workflow.approve(aid, "deny"))["status"] == "approved"

    kinds = [event["kind"] for event in EventLog(path).replay()]
    assert kinds.count("approval.requested") == 1
    assert kinds.count("approval.approved") == 1
    assert "approval.denied" not in kinds


async def test_bridge_close_cancels_and_clears_background_agents(tmp_path: Path) -> None:
    """Minor: close() reaps every background task and empties the registry."""
    from muse_cli_bridge import tui_bridge as tb

    started = asyncio.Event()
    release = asyncio.Event()
    workflow = Workflow(FakeEngine(), _log(tmp_path), memory_dir=tmp_path / "memory")

    class BlockingEngine(FakeEngine):
        def chat(self, req: ChatRequest):
            async def gen():
                started.set()
                await release.wait()
                yield Chunk(kind="final", text="late")

            return gen()

    workflow.engine = BlockingEngine()
    bridge = tb.TuiBridge(workflow=workflow)
    agent_id = await workflow.background("s", "p")
    task = workflow._agents[agent_id]["task"]
    await started.wait()

    await bridge.close()
    assert workflow._agents == {}
    assert task.done() and task.cancelled()
    release.set()


# --- fix wave C: production workdir + explicit fingerprint gate ---------------


def test_production_workflow_sites_pass_a_real_workdir(monkeypatch, tmp_path: Path) -> None:
    """Both shipped entry points give Workflow the current workspace."""
    import muse_cli_bridge.__main__ as entry
    import muse_cli_bridge.cli as cli_mod
    from muse_cli_bridge import workflow as wf_mod

    seen: list[Path | None] = []

    class SpyWorkflow(wf_mod.Workflow):
        def __init__(self, engine, log, **kwargs) -> None:
            seen.append(kwargs.get("workdir"))
            super().__init__(
                engine,
                log,
                workdir=kwargs.get("workdir") or tmp_path,
                memory_dir=kwargs.get("memory_dir"),
            )

    monkeypatch.setattr(wf_mod, "Workflow", SpyWorkflow)
    monkeypatch.setattr(entry, "Workflow", SpyWorkflow)
    monkeypatch.setattr(cli_mod, "_all_engines", lambda: {"noise": FakeEngine()})
    monkeypatch.setattr(entry, "_all_engines", lambda: {"noise": FakeEngine()})
    monkeypatch.setattr(entry, "_close_engines", lambda engines: None)
    # Never run the real serve loop in a unit test.
    monkeypatch.setattr(entry.asyncio, "run", lambda coro: coro.close())

    server, cleanup = cli_mod._cli_mcp_server()
    asyncio.run(cleanup())
    assert seen[-1] == Path.cwd()

    seen.clear()
    assert entry.main([]) == 0
    assert seen == [Path.cwd()]


async def test_gate_requires_the_stored_request_fingerprint(tmp_path: Path) -> None:
    """An approved id with a tampered fingerprint must not unlock execution."""
    from muse_cli_bridge import tui_bridge as tb

    runner = NoSpawnRunner()
    workflow = Workflow(FakeEngine(), _log(tmp_path), workdir=tmp_path)
    bridge = tb.TuiBridge(cli_runner=runner, workflow=workflow)
    first = await bridge.handle({"id": 1, "method": "download", "params": {"doc": 1}})
    aid = first["result"]["approval_id"]
    assert await workflow.approve(aid, "approve")
    assert workflow.approval_status(aid) == "approved"

    # Keep the bound action intact, corrupt only the digest: the gate now
    # consults Workflow.approval_fingerprint and must re-bind the request.
    workflow._approvals[aid]["fingerprint"] = "tampered"
    replay = await bridge.handle(
        {"id": 2, "method": "download", "params": {"doc": 1, "approval_id": aid}}
    )
    assert replay["result"]["status"] == "pending"
    assert replay["result"]["approval_id"] != aid
    assert runner.calls == []
