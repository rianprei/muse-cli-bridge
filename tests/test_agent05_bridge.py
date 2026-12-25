"""Agent 05 audit regressions for :mod:`muse_cli_bridge.tui_bridge`.

Every test is offline: engines, runners, device tools and stdout are fakes.
No credential, subprocess, gateway or real muse-cli call is involved.

The audited areas are local dispatch, timeouts, broken pipes, oversized
payloads, pushed-event ordering, ``device.mode`` opt-in, bootstrap ``connect``
fields and the ``history --thread`` flag.
"""

from __future__ import annotations

import asyncio
import json
import sys

import pytest
from muse_cli_bridge import tui_bridge as tb
from muse_cli_bridge.models import Chunk, Health

# A real route registered as GET in the vendored table: read-only, so the
# approval gate lets it reach (the fake) runner without a grant.
GET_ROUTE = "vault.luks_status"


class Recorder:
    """Runner that records calls and returns a fixed, safe result."""

    def __init__(self, result: dict | None = None) -> None:
        self.result = result if result is not None else {"ok": True}
        self.calls: list[tuple[str, list[str], float | None]] = []

    async def run(self, command: str, args: list[str], timeout: float | None = None) -> dict:
        self.calls.append((command, args, timeout))
        return dict(self.result)


class StubEngine:
    name = "stub"

    def capabilities(self) -> frozenset[str]:
        return frozenset({"chat"})

    async def health(self) -> Health:
        return Health(status="ok", detail="")

    async def chat(self, _request):
        yield Chunk(kind="final", text="ok", data={"seq": 3})

    async def close(self) -> None:
        self.closed = True


def _seqs(pushed: list[dict]) -> list[tuple[str, int]]:
    return [
        (frame["event"], frame["data"]["message"]["seq"])
        for frame in pushed
        if frame["event"] in {"message", "draft"}
    ]


# --- method dispatch ----------------------------------------------------------


async def test_hidden_device_methods_never_delegate():
    runner = Recorder()
    bridge = tb.TuiBridge(cli_runner=runner)

    # They are hidden from METHODS/palette but must still register as local.
    assert set(tb.DEVICE_METHODS) <= tb.LOCAL_METHODS
    assert not (set(tb.DEVICE_METHODS) & tb.DELEGABLE)

    for method in tb.DEVICE_METHODS:
        frame = await bridge.handle({"id": 1, "method": method, "params": {}})
        assert frame["id"] == 1
        assert ("result" in frame) != ("error" in frame)
        if "error" in frame:
            assert frame["error"]["kind"] in {
                "bad_request", "device", "approval",
            }
    assert runner.calls == []


async def test_bootstrap_and_workflow_names_are_dispatched_locally(tmp_path):
    """Protocol/bootstrap/workflow names must not fall through to a runner."""
    from muse_cli_bridge.workflow import EventLog

    runner = Recorder()
    bridge = tb.TuiBridge(
        cli_runner=runner,
        event_log=EventLog(tmp_path / "events.jsonl"),
        gateway_methods=frozenset(),
    )
    for index, method in enumerate(tb.BOOTSTRAP_LOCAL):
        frame = await bridge.handle({"id": index, "method": method, "params": {}})
        assert "result" in frame, (method, frame)
    frame = await bridge.handle({"id": 9, "method": "event_log", "params": {"kind": "x"}})
    assert "result" in frame
    # ``open`` is allowed one best-effort history read; nothing else delegates.
    assert all(call[0] == "history" for call in runner.calls)


# --- timeout handling ---------------------------------------------------------


async def test_hung_chat_stream_is_bounded_and_ends_idle():
    class HangingEngine(StubEngine):
        async def chat(self, _request):
            yield Chunk(kind="text_delta", text="partial")
            await asyncio.Event().wait()  # never finishes
            yield Chunk(kind="final", text="never")

    pushed: list[dict] = []
    runner = Recorder()
    bridge = tb.TuiBridge(
        engine=HangingEngine(),
        cli_runner=runner,
        event_sink=pushed.append,
        chat_timeout=0.01,
    )
    frame = await asyncio.wait_for(
        bridge.handle({"id": 1, "method": "send", "params": {"text": "hi"}}),
        timeout=2,
    )
    assert frame["error"] == tb.DELEGATION_FAILED
    assert pushed[-1]["event"] == "idle"
    assert pushed[-1]["data"]["replied"] is False
    # Only the best-effort history floor read may touch the runner.
    assert all(call[0] == "history" for call in runner.calls)


async def test_cli_runner_explicit_timeout_still_applies(monkeypatch):
    """The runner honours a caller timeout instead of silently using its default."""
    seen: dict = {}

    class Proc:
        returncode = 0

        async def communicate(self):
            seen["communicated"] = True
            return b'{"ok": true}', b""

    async def fake_exec(*_args, **_kwargs):
        return Proc()

    monkeypatch.setattr(asyncio, "create_subprocess_exec", fake_exec)
    result = await tb.CliRunner(timeout=0.001).run(
        "sessions", [], timeout=0.5
    )
    assert result == {"ok": True}
    assert seen["communicated"] is True


# --- BrokenPipe on emit -------------------------------------------------------


async def test_broken_stdout_stops_run_cleanly(monkeypatch):
    class FakeStdin:
        def readline(self):
            return '{"id": 1, "method": "ping"}\n'

    class BrokenStdout:
        def write(self, _text):
            raise BrokenPipeError("consumer gone")

        def flush(self):
            raise BrokenPipeError("consumer gone")

    engine = StubEngine()
    monkeypatch.setattr(sys, "stdin", FakeStdin())
    monkeypatch.setattr(sys, "stdout", BrokenStdout())
    bridge = tb.TuiBridge(engine=engine)

    # A dead pipe is a normal shutdown: no exception, no second emit.
    await asyncio.wait_for(bridge.run(), timeout=2)
    assert bridge._shutdown is True
    assert engine.closed is True


async def test_broken_event_sink_does_not_become_error_frame():
    def broken_sink(_frame: dict) -> None:
        raise BrokenPipeError("consumer gone")

    bridge = tb.TuiBridge(
        engine=StubEngine(),
        cli_runner=Recorder(result={"messages": []}),
        event_sink=broken_sink,
    )
    frame = await bridge.handle({"id": 1, "method": "send", "params": {"text": "hi"}})

    assert frame == {"id": 1, "result": {"sent": True, "baseline": 0}}
    assert bridge._shutdown is True


# --- oversized payloads -------------------------------------------------------


async def test_raw_oversized_body_rejected_before_runner():
    runner = Recorder()
    bridge = tb.TuiBridge(
        cli_runner=runner, gateway_methods=frozenset({GET_ROUTE})
    )
    frame = await bridge.handle(
        {
            "id": 1,
            "method": "raw",
            "params": {
                "method": GET_ROUTE,
                "body": {"blob": "x" * (tb.MAX_RAW_PAYLOAD_BYTES + 1)},
            },
        }
    )
    assert frame["error"] == tb.EVENT_TOO_LARGE
    assert runner.calls == []
    assert (tb.RAW_REJECTED_EVENT, {}) in bridge.events
    assert all(not data for _, data in bridge.events)  # audit, never the payload


async def test_oversized_send_text_rejected_without_engine_call():
    class CountingEngine(StubEngine):
        calls = 0

        async def chat(self, request):
            type(self).calls += 1
            yield Chunk(kind="final", text="ok")

    bridge = tb.TuiBridge(engine=CountingEngine())
    frame = await bridge.handle(
        {
            "id": 1,
            "method": "send",
            "params": {"text": "x" * (tb.MAX_RAW_PAYLOAD_BYTES + 1)},
        }
    )
    assert frame["error"] == tb.BAD_REQUEST
    assert CountingEngine.calls == 0


async def test_oversized_event_payload_keeps_fixed_error(tmp_path):
    from muse_cli_bridge.workflow import EventLog

    bridge = tb.TuiBridge(event_log=EventLog(tmp_path / "events.jsonl"))
    frame = await bridge.handle(
        {
            "id": 1,
            "method": "event_log",
            "params": {"kind": "x", "payload": {"blob": "y" * (70 * 1024)}},
        }
    )
    assert frame["error"] == tb.EVENT_TOO_LARGE
    assert not (tmp_path / "events.jsonl").exists()


# --- event ordering / seqs ----------------------------------------------------


class HistoryRunner:
    """History reads return canned rows; every other call is recorded."""

    def __init__(self, messages: list[dict] | None = None) -> None:
        self.messages = messages if messages is not None else []
        self.calls: list[tuple[str, list[str]]] = []

    async def run(self, command: str, args: list[str], timeout=None) -> dict:
        self.calls.append((command, args))
        if command == "history":
            return {"messages": list(self.messages)}
        return {"ok": True}


async def test_stale_gateway_seq_never_overwrites_user_row():
    class Engine(StubEngine):
        async def chat(self, _request):
            # Fresh chats commonly count from 1; it must not collide with our row.
            yield Chunk(kind="final", text="ok", data={"seq": 1})

    pushed: list[dict] = []
    bridge = tb.TuiBridge(
        engine=Engine(), cli_runner=HistoryRunner(), event_sink=pushed.append
    )
    await bridge.handle({"id": 1, "method": "open", "params": {"session_id": "s1"}})
    pushed.clear()
    frame = await bridge.handle({"id": 2, "method": "send", "params": {"text": "hi"}})

    assert "result" in frame
    rows = _seqs(pushed)
    assert rows[0] == ("message", 1)
    assert rows[-1] == ("message", 2)
    assert len({seq for _, seq in rows}) == 2


async def test_history_and_gateway_seqs_are_preserved():
    class Engine(StubEngine):
        async def chat(self, _request):
            yield Chunk(kind="final", text="ok", data={"seq": 102})

    pushed: list[dict] = []
    runner = HistoryRunner([{"seq": 100, "role": "user", "text": "old"}])
    bridge = tb.TuiBridge(engine=Engine(), cli_runner=runner, event_sink=pushed.append)
    await bridge.handle({"id": 1, "method": "open", "params": {"session_id": "s1"}})
    pushed.clear()
    frame = await bridge.handle({"id": 2, "method": "send", "params": {"text": "hi"}})

    assert frame["result"] == {"sent": True, "baseline": 100}
    assert _seqs(pushed) == [("message", 101), ("draft", 102), ("message", 102)]


async def test_switching_chats_resets_the_local_seq_floor():
    pushed: list[dict] = []
    bridge = tb.TuiBridge(
        engine=StubEngine(), cli_runner=HistoryRunner(), event_sink=pushed.append
    )
    await bridge.handle({"id": 1, "method": "open", "params": {"session_id": "side-a"}})
    await bridge.handle({"id": 2, "method": "send", "params": {"text": "hi"}})
    await bridge.handle({"id": 3, "method": "open", "params": {"session_id": "side-b"}})
    pushed.clear()
    frame = await bridge.handle({"id": 4, "method": "send", "params": {"text": "hi"}})

    assert "result" in frame
    # side-a's reply used seq 3; without a per-thread reset side-b would start
    # at 4. The bridge-local counter (2) is used instead.
    assert _seqs(pushed)[0] == ("message", 2)


async def test_rows_stay_monotonic_when_history_is_stale():
    class Engine(StubEngine):
        async def chat(self, _request):
            yield Chunk(kind="final", text="ok", data={"seq": 50})

    pushed: list[dict] = []
    # History never sees the just-pushed reply (lagging CLI/poll).
    bridge = tb.TuiBridge(
        engine=Engine(), cli_runner=HistoryRunner(), event_sink=pushed.append
    )
    for rid in (1, 2):
        frame = await bridge.handle(
            {"id": rid, "method": "send", "params": {"text": "hi"}}
        )
        assert "result" in frame

    seqs = [seq for _, seq in _seqs(pushed)]
    # A draft and its final row deliberately share one seq (the TUI replaces
    # the draft in place); across sends the rows must still move forward.
    assert seqs == [1, 50, 50, 51, 52, 52]
    assert seqs == sorted(seqs)


# --- device.mode auto opt-in --------------------------------------------------


class FakeTools:
    def __init__(self) -> None:
        self.mode = "on-request"
        self.calls: list[object] = []

    def approval_mode(self) -> str:
        return self.mode

    def set_approval_mode(self, mode: str) -> str:
        self.calls.append(mode)
        self.mode = mode
        return mode


async def test_device_mode_accepts_explicit_auto_and_reads_it_back():
    tools = FakeTools()
    bridge = tb.TuiBridge(device_tools=tools)
    frame = await bridge.handle(
        {"id": 1, "method": "device.mode", "params": {"mode": "auto"}}
    )
    assert frame == {"id": 1, "result": {"mode": "auto"}}
    assert tools.calls == ["auto"]
    again = await bridge.handle({"id": 2, "method": "device.mode"})
    assert again["result"] == {"mode": "auto"}


@pytest.mark.parametrize(
    "bad", ["AUTO", "auto ", "", True, 1, {"mode": "auto"}, ["auto"]]
)
async def test_device_mode_rejects_noncanonical_values(bad):
    tools = FakeTools()
    bridge = tb.TuiBridge(device_tools=tools)
    frame = await bridge.handle(
        {"id": 1, "method": "device.mode", "params": {"mode": bad}}
    )
    assert frame["error"] == tb.APPROVAL_MODE_INVALID
    assert tools.calls == []


async def test_device_mode_fails_closed_without_tools():
    bridge = tb.TuiBridge(device_tools=None)
    frame = await bridge.handle(
        {"id": 1, "method": "device.mode", "params": {"mode": "auto"}}
    )
    assert frame["error"] == tb.APPROVAL_MODE_INVALID
    read = await bridge.handle({"id": 2, "method": "device.mode"})
    assert read["result"] == {"mode": "on-request"}


# --- bootstrap connect fields -------------------------------------------------


async def test_connect_fields_are_typed_and_secret_free():
    class Transport:
        vm_id = " vm-123 "
        hatch_token = "HATCH_TOKEN_DO_NOT_ECHO"

    class Engine(StubEngine):
        def __init__(self) -> None:
            self._transport = Transport()

    bridge = tb.TuiBridge(engine=Engine())
    frame = await bridge.handle(
        {"id": 1, "method": "connect", "params": {"ignored": "secret"}}
    )
    assert frame == {
        "id": 1,
        "result": {
            "vm_id": "vm-123",
            "chat": {"session_id": None, "title": "main chat"},
            "identity": {"name": "stub"},
        },
    }
    encoded = json.dumps(frame)
    assert "HATCH_TOKEN_DO_NOT_ECHO" not in encoded
    assert "ignored" not in encoded


async def test_connect_uses_cached_vm_id_when_transport_has_none():
    class Transport:
        vm_id = None
        hatch_token = "TOKEN_DO_NOT_ECHO"

        def _known_vm_id(self) -> str:
            return "  cached-vm  "

    class Engine(StubEngine):
        def __init__(self) -> None:
            self._transport = Transport()

    frame = await tb.TuiBridge(engine=Engine()).handle({"id": 1, "method": "connect"})
    assert frame["result"]["vm_id"] == "cached-vm"
    assert "TOKEN_DO_NOT_ECHO" not in json.dumps(frame)


async def test_connect_survives_broken_vm_cache():
    class Transport:
        vm_id = None

        def _known_vm_id(self) -> str:
            raise RuntimeError("no cache")

    class Engine(StubEngine):
        def __init__(self) -> None:
            self._transport = Transport()

    frame = await tb.TuiBridge(engine=Engine()).handle({"id": 1, "method": "connect"})
    assert frame["result"]["vm_id"] == ""


async def test_connect_without_engine_keeps_protocol_shape():
    bridge = tb.TuiBridge()
    frame = await bridge.handle({"id": 1, "method": "connect"})
    assert frame["result"] == {
        "vm_id": "",
        "chat": {"session_id": None, "title": "main chat"},
        "identity": None,
    }


# --- history thread flag ------------------------------------------------------


async def test_open_side_chat_uses_thread_flag_only():
    runner = HistoryRunner()
    bridge = tb.TuiBridge(cli_runner=runner)
    frame = await bridge.handle(
        {"id": 1, "method": "open", "params": {"session_id": "thread-42"}}
    )
    assert frame["result"]["chat"]["session_id"] == "thread-42"
    assert runner.calls == [("history", ["--thread=thread-42"])]
    assert all("--session_id" not in arg for _, args in runner.calls for arg in args)


async def test_empty_session_id_does_not_inherit_open_thread():
    runner = HistoryRunner()
    bridge = tb.TuiBridge(cli_runner=runner)
    await bridge.handle({"id": 1, "method": "open", "params": {"session_id": "thread-1"}})
    runner.calls.clear()

    await bridge.handle({"id": 2, "method": "open", "params": {"session_id": ""}})
    assert runner.calls == [("history", [])]


async def test_thread_flag_is_trimmed_and_bounded():
    runner = HistoryRunner()
    bridge = tb.TuiBridge(cli_runner=runner)
    long_id = "  " + "t" * 900 + "  "
    await bridge.handle(
        {"id": 1, "method": "open", "params": {"session_id": long_id}}
    )
    assert runner.calls == [("history", ["--thread=" + "t" * 500])]
