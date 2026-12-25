"""Agent 15: device-link edge cases (id collisions, timeouts, size fallbacks)."""

from __future__ import annotations

import asyncio
import json
import time

import pytest
from muse_cli_bridge.device.dedupe import DedupeJournal
from muse_cli_bridge.device.framing import (
    MAX_OUTBOUND_MESSAGE,
    ControlMessageDecoder,
    FrameError,
    decode_service,
    decode_service_frame,
    decode_transport_frame,
    encode_control_message,
)
from muse_cli_bridge.device.link import MAX_INVOKE_ID, DeviceLink, LinkError


class FakeTransport:
    def __init__(self) -> None:
        self.inbound: asyncio.Queue[dict] = asyncio.Queue()
        self.sent: list[bytes] = []
        self.closed = False
        self.send_gate: asyncio.Event | None = None

    async def connect(self, vm_id: str, token: str) -> None:
        return None

    async def send_frames(self, frames: list[bytes]) -> None:
        if self.send_gate is not None:
            await self.send_gate.wait()
        self.sent.extend(frames)

    async def recv_frame(self, timeout: float | None = None) -> dict | None:
        return await asyncio.wait_for(self.inbound.get(), timeout=0.05)

    async def close(self) -> None:
        self.closed = True


class CountingTools:
    def __init__(self, result: dict | None = None, gate: asyncio.Event | None = None) -> None:
        self.calls: list[tuple[str | None, str, dict]] = []
        self.result = result or {"ok": True, "payload": {"seen": 1}}
        self.gate = gate
        self.closed = False

    async def dispatch(self, command, params, *, invoke_id=None):
        self.calls.append((invoke_id, command, params))
        if self.gate is not None:
            await self.gate.wait()
        return self.result

    async def close(self) -> None:
        self.closed = True


class SlowTools(CountingTools):
    def __init__(self, delay: float = 0.5) -> None:
        super().__init__()
        self.delay = delay

    async def dispatch(self, command, params, *, invoke_id=None):
        await asyncio.sleep(self.delay)
        return await super().dispatch(command, params, invoke_id=invoke_id)


def messages(frames: list[bytes]) -> list[dict]:
    decoder = ControlMessageDecoder()
    out: list[dict] = []
    for frame in frames:
        _ident, _index, _count, record = decode_transport_frame(frame)
        _service, service_frame = decode_service(record)
        out.extend(decoder.feed(decode_service_frame(service_frame)["body"]))
    return out


def control_frame(message: dict, **overrides: object) -> dict:
    frame: dict = {
        "id": 1,
        "type": "response",
        "status": 200,
        "body": encode_control_message(message),
        "end": False,
    }
    frame.update(overrides)
    return frame


def invoke(invoke_id: object, command: str = "code.read", **extra: object) -> dict:
    return {
        "id": invoke_id,
        "type": "req",
        "method": "link.invoke",
        "command": command,
        "params": {"path": "a.txt"},
        **extra,
    }


async def until(predicate, timeout_s: float = 2.0) -> None:
    deadline = time.monotonic() + timeout_s
    while time.monotonic() < deadline:
        if predicate():
            return
        await asyncio.sleep(0.002)
    pytest.fail("condition not met in time")


def make_link(transport, tools, **kwargs) -> DeviceLink:
    link = DeviceLink(
        {"vm_id": "vm-test", "vm_auth_token": "NOT_A_REAL_TOKEN"},
        "homelink-test",
        transport=transport,
        tools=tools,
        platform_name="linux",
        **kwargs,
    )
    link._registered.set()
    return link


def results(transport: FakeTransport) -> list[dict]:
    return [m for m in messages(transport.sent) if m.get("method") == "link.result"]


# --- invoke id collisions -----------------------------------------------------


def test_completed_invoke_is_answered_at_most_once():
    async def scenario() -> None:
        transport = FakeTransport()
        tools = CountingTools()
        link = make_link(transport, tools)
        task = asyncio.create_task(link.connect_once())
        await until(lambda: bool(link._register_id))
        transport.inbound.put_nowait(control_frame({"id": link._register_id}))
        await until(lambda: link._registered.is_set())

        transport.inbound.put_nowait(control_frame(invoke("inv-replay")))
        await until(lambda: len(results(transport)) == 1)
        transport.inbound.put_nowait(control_frame(invoke("inv-replay")))
        await asyncio.sleep(0.05)

        assert len(tools.calls) == 1
        assert len(results(transport)) == 1
        assert results(transport)[0]["id"] == "inv-replay"
        assert results(transport)[0]["ok"] is True
        if not task.done():
            task.cancel()
        with pytest.raises((asyncio.CancelledError, LinkError)):
            await task

    asyncio.run(scenario())


def test_seen_and_journal_ids_short_circuit_to_already_completed(tmp_path):
    async def scenario() -> None:
        seen_transport = FakeTransport()
        seen_tools = CountingTools()
        seen_link = make_link(seen_transport, seen_tools)
        seen_link._seen["inv-seen"] = None
        seen_link._dispatch_invoke(invoke("inv-seen"))
        await until(lambda: bool(seen_transport.sent))
        assert results(seen_transport)[0]["error"] == "already_completed"
        assert seen_tools.calls == []

        journal_path = tmp_path / "dedupe.json"
        journal = DedupeJournal(journal_path)
        journal.add("inv-other-replica")
        journal_transport = FakeTransport()
        journal_tools = CountingTools()
        journal_link = make_link(journal_transport, journal_tools, journal=journal)
        journal_link._dispatch_invoke(invoke("inv-other-replica"))
        await until(lambda: bool(journal_transport.sent))
        assert results(journal_transport)[0]["error"] == "already_completed"
        assert journal_tools.calls == []

    asyncio.run(scenario())


def test_invalid_invoke_ids_are_ignored_and_numeric_id_is_coerced():
    async def scenario() -> None:
        transport = FakeTransport()
        tools = CountingTools()
        link = make_link(transport, tools)
        for invalid in (None, "", "x" * (MAX_INVOKE_ID + 1)):
            link._dispatch_invoke(invoke(invalid))
        await asyncio.sleep(0.02)
        assert tools.calls == []
        assert transport.sent == []

        link._dispatch_invoke(invoke(1234))
        await until(lambda: bool(tools.calls))
        assert tools.calls[0][0] == "1234"
        await until(lambda: bool(results(transport)))
        assert results(transport)[0]["id"] == "1234"

    asyncio.run(scenario())


def test_registration_ack_id_cannot_be_spoofed_by_an_invoke():
    link = make_link(FakeTransport(), CountingTools())
    link._registered.clear()
    link._register_id = "reg-fixed"
    link._handle_control_message(invoke("reg-fixed"))
    assert not link._registered.is_set()
    with pytest.raises(LinkError) as exc:
        link._handle_control_message({"id": "reg-fixed", "error": "bad"})
    assert exc.value.code == "registration_failed"
    link._handle_control_message({"id": "reg-fixed"})
    assert link._registered.is_set()
    with pytest.raises(LinkError) as exc:
        link._handle_control_message({"event": "link.unpaired"})
    assert exc.value.code == "device_unpaired"


# --- timeout paths ------------------------------------------------------------


def test_invoke_timeout_returns_fixed_error_code():
    async def scenario() -> None:
        transport = FakeTransport()
        link = make_link(transport, SlowTools(delay=0.5))
        link.watchdog_s = 0.05
        link._dispatch_invoke(invoke("inv-timeout", timeout_ms=10))
        await until(lambda: bool(results(transport)))
        assert results(transport)[0]["ok"] is False
        assert results(transport)[0]["error"] == "invoke_timeout"

    asyncio.run(scenario())


def test_read_failures_map_to_fixed_codes():
    class RecvTransport(FakeTransport):
        def __init__(self, frame: dict | None = None, error: BaseException | None = None) -> None:
            super().__init__()
            self.frame = frame
            self.error = error

        async def recv_frame(self, timeout: float | None = None) -> dict | None:
            if self.error is not None:
                raise self.error
            return self.frame

    cases = [
        (RecvTransport(error=TimeoutError()), "connection_timeout"),
        (RecvTransport(error=FrameError("bad")), "protocol_error"),
        (RecvTransport(control_frame({}, type="reset")), "protocol_error"),
        (RecvTransport(control_frame({}, status=500)), "connection_failed"),
        (RecvTransport(control_frame({}, end=True)), "connection_closed"),
    ]
    for transport, code in cases:
        link = make_link(transport, CountingTools())
        with pytest.raises(LinkError) as exc:
            asyncio.run(link._read_one())
        assert exc.value.code == code


def test_wedged_send_is_bounded_by_the_watchdog():
    async def scenario() -> None:
        gate = asyncio.Event()
        transport = FakeTransport()
        transport.send_gate = gate
        tools = CountingTools()
        link = make_link(transport, tools)
        link.watchdog_s = 0.05
        link._dispatch_invoke(invoke("inv-wedged"))
        await until(lambda: "inv-wedged" not in link._inflight)
        assert transport.sent == []
        assert "inv-wedged" in link._completed
        await link.close()

    asyncio.run(scenario())


# --- oversized results and concurrent sends ----------------------------------


def test_oversized_result_is_replaced_by_fixed_code():
    async def scenario() -> None:
        huge = {"ok": True, "payload": {"blob": "x" * (MAX_OUTBOUND_MESSAGE + 1)}}
        transport = FakeTransport()
        link = make_link(transport, CountingTools(result=huge))
        link._dispatch_invoke(invoke("inv-huge"))
        await until(lambda: bool(results(transport)))
        assert results(transport) == [
            {
                "method": "link.result",
                "id": "inv-huge",
                "ok": False,
                "error": "result_too_large",
            }
        ]
        assert "blob" not in json.dumps(results(transport))

    asyncio.run(scenario())


def test_concurrent_result_sends_for_one_id_produce_one_frame():
    async def scenario() -> None:
        gate = asyncio.Event()
        transport = FakeTransport()
        transport.send_gate = gate
        link = make_link(transport, CountingTools())
        tasks = [
            asyncio.create_task(
                link._send_result_once("inv-race", {"ok": True, "payload": {"n": index}})
            )
            for index in range(8)
        ]
        await asyncio.sleep(0.01)
        gate.set()
        await asyncio.gather(*tasks)
        assert len(transport.sent) == 1
        assert results(transport)[0]["payload"] == {"n": 0}

    asyncio.run(scenario())


def test_close_cancels_inflight_invoke_and_closes_tools():
    async def scenario() -> None:
        gate = asyncio.Event()
        transport = FakeTransport()
        tools = CountingTools(gate=gate)
        link = make_link(transport, tools)
        link._dispatch_invoke(invoke("inv-open"))
        await until(lambda: "inv-open" in link._inflight)
        await link.close()
        assert link._inflight == {}
        assert tools.closed is True
        assert transport.closed is True

    asyncio.run(scenario())


class IdleTransport(FakeTransport):
    """Times out *idle_reads* times, then delivers a stream end."""

    def __init__(self, idle_reads: int, ping_error: BaseException | None = None) -> None:
        super().__init__()
        self.idle_reads = idle_reads
        self.ping_error = ping_error
        self.pings = 0
        self.timeouts: list[float | None] = []

    async def recv_frame(self, timeout: float | None = None) -> dict | None:
        self.timeouts.append(timeout)
        if self.idle_reads:
            self.idle_reads -= 1
            raise TimeoutError()
        return control_frame({}, end=True)

    async def ping(self) -> None:
        self.pings += 1
        if self.ping_error is not None:
            raise self.ping_error


def test_idle_link_pings_instead_of_disconnecting():
    transport = IdleTransport(idle_reads=3)
    link = make_link(transport, CountingTools(), keepalive_s=7.0)
    with pytest.raises(LinkError) as exc:
        asyncio.run(link._serve())
    assert exc.value.code == "connection_closed"
    assert transport.pings == 3
    assert transport.timeouts == [7.0] * 4


def test_failed_keepalive_ping_is_a_connection_timeout():
    transport = IdleTransport(idle_reads=1, ping_error=OSError("broken pipe"))
    link = make_link(transport, CountingTools())
    with pytest.raises(LinkError) as exc:
        asyncio.run(link._serve())
    assert exc.value.code == "connection_timeout"
    assert transport.pings == 1


def test_curl_websocket_timeout_maps_to_timeout_error():
    from curl_cffi.requests import WebSocket, WebSocketTimeout

    from muse_cli_bridge.device.link import DeviceTransport

    class IdleSocket(WebSocket):  # slots: recv cannot be patched on an instance
        __module__ = "curl_cffi.requests.websockets"

        def recv(self, *, timeout=None):
            raise WebSocketTimeout("idle")

    with pytest.raises(TimeoutError):
        DeviceTransport._recv_raw(IdleSocket(), 1.0)
