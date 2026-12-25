"""Offline reliability tests for the device link (no sockets, no real Noise).

Every transport and tool here is a local fake. Tests drive ``DeviceLink`` over
its real control framing so reconnect, dedupe and shutdown behaviour is
observed end to end without touching the network or writing credentials.
"""

from __future__ import annotations

import asyncio
import inspect
import logging
from collections.abc import Callable
from contextlib import asynccontextmanager
from typing import Any

import pytest
from muse_cli_bridge.device.framing import (
    ControlMessageDecoder,
    decode_service,
    decode_service_frame,
    decode_transport_frame,
    encode_control_message,
)
from muse_cli_bridge.device.link import DeviceLink, LinkError

VM = {"vm_id": "vm-abc", "vm_auth_token": "VM_SECRET"}
TOKEN = "VM_SECRET"


def _messages(frames: list[bytes]) -> list[dict[str, Any]]:
    """Decode the control messages carried by a list of transport frames."""
    decoder = ControlMessageDecoder()
    out: list[dict[str, Any]] = []
    for frame in frames:
        _ident, _index, _count, record = decode_transport_frame(frame)
        _service, service_frame = decode_service(record)
        decoded = decode_service_frame(service_frame)
        out.extend(decoder.feed(decoded.get("body") or b""))
    return out


def _results(frames: list[bytes], invoke_id: str | None = None) -> list[dict[str, Any]]:
    return [
        message
        for message in _messages(frames)
        if message.get("method") == "link.result"
        and (invoke_id is None or message.get("id") == invoke_id)
    ]


def _control_frame(message: dict[str, Any], *, end: bool = False) -> dict[str, Any]:
    return {
        "id": 1,
        "type": "response",
        "status": 200,
        "body": encode_control_message(message),
        "end": end,
    }


def _end_frame() -> dict[str, Any]:
    return {"id": 1, "type": "body", "body": b"", "end": True}


def _invoke(invoke_id: str, command: str = "code.read") -> dict[str, Any]:
    return {
        "type": "req",
        "id": invoke_id,
        "method": "link.invoke",
        "command": command,
        "params": {"path": "a.txt"},
    }


class QueueTransport:
    """Records frames and serves scripted inbound frames from a queue."""

    def __init__(self, *, fail_result_sends: int = 0, block_result_sends: bool = False) -> None:
        self.inbound: asyncio.Queue[Any] = asyncio.Queue()
        self.frames: list[bytes] = []
        self.connects = 0
        self.closes = 0
        self.fail_result_sends = fail_result_sends
        self.block_result_sends = block_result_sends
        self.send_gate = asyncio.Event()

    async def connect(self, vm_id: str, token: str) -> None:
        self.connects += 1

    async def send_frames(self, frames: list[bytes]) -> None:
        if any(message.get("method") == "link.result" for message in _messages(frames)):
            if self.fail_result_sends > 0:
                self.fail_result_sends -= 1
                raise LinkError("not_connected")
            if self.block_result_sends:
                await self.send_gate.wait()
        self.frames.extend(frames)

    async def recv_frame(self, timeout: float | None = None) -> dict[str, Any] | None:
        item = await asyncio.wait_for(self.inbound.get(), timeout=0.1 if timeout is None else timeout)
        if isinstance(item, BaseException):
            raise item
        return item

    async def close(self) -> None:
        self.closes += 1


class FlappingTransport(QueueTransport):
    """Registers each connection, then drops it straight away."""

    def __init__(self) -> None:
        super().__init__()
        self._answered: set[str] = set()

    async def recv_frame(self, timeout: float | None = None) -> dict[str, Any] | None:
        ids = [
            message.get("id")
            for message in _messages(self.frames)
            if message.get("method") == "link.register"
        ]
        if ids and ids[-1] not in self._answered:
            self._answered.add(ids[-1])
            return _control_frame({"id": ids[-1]})
        raise LinkError("connection_closed")


class FailThenRegisterTransport(FlappingTransport):
    def __init__(self, failures: int = 2) -> None:
        super().__init__()
        self.failures = failures

    async def connect(self, vm_id: str, token: str) -> None:
        await super().connect(vm_id, token)
        if self.connects <= self.failures:
            raise LinkError("connection_failed")


class RefreshFlapTransport(FlappingTransport):
    """Fail, register-then-drop, fail again: two distinct outages."""

    async def connect(self, vm_id: str, token: str) -> None:
        await super().connect(vm_id, token)
        if self.connects in (1, 3):
            raise LinkError("connection_failed")


class FailingTransport(QueueTransport):
    async def connect(self, vm_id: str, token: str) -> None:
        self.connects += 1
        raise LinkError("connection_failed")


class BrokenCloseTransport(FailingTransport):
    async def close(self) -> None:
        self.closes += 1
        raise OSError("SENSITIVE_CLOSE_DETAIL")


class Tools:
    def __init__(self, handler: Callable[..., Any] | None = None) -> None:
        self.calls: list[tuple[str | None, str, dict[str, Any]]] = []
        self.handler = handler
        self.closed = 0

    async def dispatch(
        self, command: str, params: dict[str, Any] | None = None, *, invoke_id: str | None = None
    ) -> dict[str, Any]:
        self.calls.append((invoke_id, command, dict(params or {})))
        if self.handler is None:
            return {"ok": True, "payload": {"seen": len(self.calls)}}
        value = self.handler(command, params, invoke_id)
        if inspect.isawaitable(value):
            value = await value
        return value

    async def close(self) -> None:
        self.closed += 1


def _link(
    transport: Any,
    tools: Tools,
    *,
    backoff: tuple[float, ...] = (0.001,),
    reset_s: float = 0.0,
    **kwargs: Any,
) -> DeviceLink:
    return DeviceLink(
        dict(VM),
        "homelink-abc123",
        transport=transport,
        tools=tools,
        display_name="offline test CLI",
        platform_name="linux",
        reconnect_backoff=backoff,
        backoff_reset_s=reset_s,
        **kwargs,
    )


async def _until(predicate: Callable[[], bool], *, timeout: float = 1.0) -> None:
    loop = asyncio.get_running_loop()
    deadline = loop.time() + timeout
    while not predicate():
        if loop.time() >= deadline:
            pytest.fail("condition was not met in time")
        await asyncio.sleep(0.002)


async def _auto_register(transport: QueueTransport, link: DeviceLink, stop: asyncio.Event) -> None:
    seen: set[str] = set()
    while not stop.is_set():
        register_id = link._register_id
        if register_id and register_id not in seen:
            seen.add(register_id)
            transport.inbound.put_nowait(_control_frame({"id": register_id}))
        await asyncio.sleep(0.002)


@asynccontextmanager
async def _run_with_driver(link: DeviceLink, transport: QueueTransport):
    """Start run() plus a helper that answers each link.register."""
    stop = asyncio.Event()
    task = asyncio.create_task(link.run())
    driver = asyncio.create_task(_auto_register(transport, link, stop))
    try:
        yield task
    finally:
        stop.set()
        driver.cancel()
        with pytest.raises(asyncio.CancelledError):
            await driver
        task.cancel()
        with pytest.raises(asyncio.CancelledError):
            await task


# --- reconnect / backoff ------------------------------------------------------


def test_flapping_registration_escalates_backoff():
    """A register-and-drop loop must not hot-loop at the first backoff delay."""

    async def scenario() -> None:
        transport = FlappingTransport()
        link = _link(transport, Tools(), backoff=(0.001, 0.001, 0.001, 5.0), reset_s=30.0)
        task = asyncio.create_task(link.run())
        try:
            await _until(lambda: transport.connects >= 4)
            await asyncio.sleep(0.05)
            assert transport.connects == 4  # capped 5s delay stops further attempts
            assert link._backoff_index >= 4
        finally:
            task.cancel()
            with pytest.raises(asyncio.CancelledError):
                await task

    asyncio.run(scenario())


def test_stable_session_resets_backoff():
    """Only a session that stayed up clears the failure streak."""

    async def scenario() -> None:
        transport = FailThenRegisterTransport()
        link = _link(transport, Tools(), backoff=(0.001, 0.001), reset_s=0.0)
        task = asyncio.create_task(link.run())
        try:
            await _until(lambda: transport.connects >= 3)
            # The reset happens first, then the next delay consumes one slot.
            assert link._backoff_index <= 1
        finally:
            task.cancel()
            with pytest.raises(asyncio.CancelledError):
                await task

    asyncio.run(scenario())


def test_broken_transport_close_does_not_kill_reconnect_loop(caplog):
    async def scenario() -> None:
        transport = BrokenCloseTransport()
        link = _link(transport, Tools())
        task = asyncio.create_task(link.run())
        try:
            await _until(lambda: transport.connects >= 3)
            assert not task.done()
        finally:
            task.cancel()
            with pytest.raises(asyncio.CancelledError):
                await task

    with caplog.at_level(logging.DEBUG):
        asyncio.run(scenario())
    assert "SENSITIVE_CLOSE_DETAIL" not in caplog.text


# --- dedupe across reconnects -------------------------------------------------


def test_completed_result_is_not_resent_after_reconnect():
    async def scenario() -> None:
        transport = QueueTransport()
        tools = Tools()
        link = _link(transport, tools)
        async with _run_with_driver(link, transport) as task:
            await _until(lambda: link._registered.is_set())
            transport.inbound.put_nowait(_control_frame(_invoke("inv-1")))
            await _until(lambda: len(_results(transport.frames, "inv-1")) == 1)
            transport.inbound.put_nowait(_end_frame())

            await _until(lambda: transport.connects >= 2 and link._registered.is_set())
            transport.inbound.put_nowait(_control_frame(_invoke("inv-1")))
            await asyncio.sleep(0.05)

            assert len(tools.calls) == 1
            assert len(_results(transport.frames, "inv-1")) == 1
            assert not task.done()

    asyncio.run(scenario())


def test_failed_result_send_is_retried_from_cache_after_reconnect():
    async def scenario() -> None:
        transport = QueueTransport(fail_result_sends=1)
        tools = Tools()
        link = _link(transport, tools)
        async with _run_with_driver(link, transport):
            await _until(lambda: link._registered.is_set())
            transport.inbound.put_nowait(_control_frame(_invoke("inv-2")))
            await _until(lambda: len(tools.calls) == 1)
            await asyncio.sleep(0.02)
            assert not _results(transport.frames, "inv-2")

            transport.inbound.put_nowait(_end_frame())
            await _until(lambda: transport.connects >= 2 and link._registered.is_set())
            transport.inbound.put_nowait(_control_frame(_invoke("inv-2")))
            await _until(lambda: len(_results(transport.frames, "inv-2")) == 1)
            assert len(tools.calls) == 1

    asyncio.run(scenario())


# --- oversized / malformed results, watchdogs ---------------------------------


@pytest.mark.parametrize(
    "payload",
    [
        {"blob": "SUPERSECRET_PAYLOAD" * 20000},  # > MAX_OUTBOUND_MESSAGE
        {"blob": b"SUPERSECRET_PAYLOAD"},  # not JSON serializable
    ],
    ids=["oversized", "unserializable"],
)
def test_undeliverable_result_falls_back_to_fixed_error(payload, caplog):
    secret = "SUPERSECRET_PAYLOAD"

    async def scenario() -> None:
        transport = QueueTransport()
        tools = Tools(lambda *_args: {"ok": True, "payload": payload})
        link = _link(transport, tools)

        async with _run_with_driver(link, transport):
            await _until(lambda: link._registered.is_set())
            transport.inbound.put_nowait(_control_frame(_invoke("inv-3")))
            await _until(lambda: len(_results(transport.frames, "inv-3")) == 1)
            result = _results(transport.frames, "inv-3")[0]
            assert result["error"] == "result_too_large"
            assert secret not in repr(result)

    with caplog.at_level(logging.DEBUG):
        asyncio.run(scenario())
    assert secret not in caplog.text


def test_wedged_result_send_is_watchdogged():
    async def scenario() -> None:
        transport = QueueTransport(block_result_sends=True)
        tools = Tools()
        link = _link(transport, tools)
        link.watchdog_s = 0.05

        async with _run_with_driver(link, transport):
            await _until(lambda: link._registered.is_set())
            transport.inbound.put_nowait(_control_frame(_invoke("inv-4")))
            await _until(lambda: len(tools.calls) == 1)
            await _until(lambda: not link._inflight)
            assert not _results(transport.frames, "inv-4")
            transport.send_gate.set()

    asyncio.run(scenario())


# --- credential refresh callback ----------------------------------------------


def test_refresh_callback_exception_keeps_credentials(caplog):
    secret = TOKEN

    def callback() -> dict[str, str]:
        raise RuntimeError("callback leaked " + secret)

    link = _link(FailingTransport(), Tools(), once=True, on_connection_failed=callback)
    with caplog.at_level(logging.DEBUG):
        asyncio.run(link.run())
    assert link.vm == VM
    assert secret not in caplog.text


def test_refresh_callback_rejects_oversized_token(caplog):
    secret = "FRESH_SECRET"

    async def callback() -> dict[str, str]:
        return {"vm_id": "vm-new", "vm_auth_token": secret + "X" * 5000}

    link = _link(FailingTransport(), Tools(), once=True, on_connection_failed=callback)
    with caplog.at_level(logging.DEBUG):
        asyncio.run(link.run())
    assert link.vm == VM
    assert secret not in caplog.text


def test_async_refresh_callback_updates_credentials(caplog):
    secret = "FRESH_SECRET"

    async def callback() -> dict[str, str]:
        return {"vm_id": "vm-new", "vm_auth_token": secret}

    transport = FailingTransport()
    link = _link(transport, Tools(), once=True, on_connection_failed=callback)
    with caplog.at_level(logging.DEBUG):
        asyncio.run(link.run())
    assert link.vm == {"vm_id": "vm-new", "vm_auth_token": secret}
    assert secret not in caplog.text


def test_refresh_hook_rearmed_after_registration_even_when_flapping():
    async def scenario() -> None:
        calls: list[int] = []

        def callback() -> dict[str, str]:
            calls.append(1)
            return {"vm_id": "vm-new", "vm_auth_token": "FRESH_SECRET"}

        link = _link(
            RefreshFlapTransport(),
            Tools(),
            backoff=(0.001,),
            reset_s=30.0,
            on_connection_failed=callback,
        )
        task = asyncio.create_task(link.run())
        try:
            await _until(lambda: len(calls) >= 2)
            assert len(calls) == 2
        finally:
            task.cancel()
            with pytest.raises(asyncio.CancelledError):
                await task

    asyncio.run(scenario())


# --- clean shutdown -----------------------------------------------------------


def test_close_cancels_inflight_invokes_and_is_idempotent():
    async def scenario() -> None:
        gate = asyncio.Event()

        async def handler(*_args: Any) -> dict[str, Any]:
            await gate.wait()
            return {"ok": True, "payload": {}}

        transport = QueueTransport()
        tools = Tools(handler)
        link = _link(transport, tools)
        link.watchdog_s = 0.05
        task = asyncio.create_task(link.connect_once())
        try:
            await _until(lambda: bool(link._register_id))
            transport.inbound.put_nowait(_control_frame({"id": link._register_id}))
            await _until(lambda: link._registered.is_set())
            transport.inbound.put_nowait(_control_frame(_invoke("inv-5")))
            await _until(lambda: bool(link._inflight))
            await link.close()
            assert not link._inflight
            assert transport.closes == 1
            assert tools.closed == 1
            await link.close()
            assert transport.closes == 1
            assert tools.closed == 1
            gate.set()
        finally:
            task.cancel()
            with pytest.raises(asyncio.CancelledError):
                await task

    asyncio.run(scenario())
