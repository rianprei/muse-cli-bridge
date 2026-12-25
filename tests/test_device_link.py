"""Offline framing/link tests: exact bytes, dedupe, concurrency and secrecy."""

from __future__ import annotations

import asyncio
import json
import logging
import struct

import pytest
from muse_cli_bridge.device.framing import (
    ControlMessageDecoder,
    application_request,
    body_chunk_frame,
    bytes_field,
    decode_service,
    decode_service_frame,
    decode_transport_frame,
    encode_control_message,
    encode_service,
    reset_frame,
    str_field,
    uint,
)
from muse_cli_bridge.device.link import DeviceLink, DeviceTransport, LinkError


def control_messages(frames: list[bytes]) -> list[dict]:
    decoder = ControlMessageDecoder()
    messages: list[dict] = []
    for frame in frames:
        _id, _index, _count, record = decode_transport_frame(frame)
        _service, service_frame = decode_service(record)
        decoded = decode_service_frame(service_frame)
        messages.extend(decoder.feed(decoded["body"]))
    return messages


def control_frame(message: dict) -> dict:
    return {
        "id": 1,
        "type": "response",
        "status": 200,
        "body": encode_control_message(message),
        "end": False,
    }


class FakeTransport:
    def __init__(self) -> None:
        self.inbound: asyncio.Queue[dict] = asyncio.Queue()
        self.sent: list[bytes] = []
        self.closed = False
        self.credentials: tuple[str, str] | None = None

    async def connect(self, vm_id: str, token: str) -> None:
        self.credentials = (vm_id, token)

    async def send_frames(self, frames: list[bytes]) -> None:
        self.sent.extend(frames)

    async def recv_frame(self, timeout: float | None = None) -> dict | None:
        return await asyncio.wait_for(self.inbound.get(), timeout=0.05)

    async def close(self) -> None:
        self.closed = True


class CountingTools:
    def __init__(self, gate: asyncio.Event | None = None) -> None:
        self.calls: list[tuple[str | None, str, dict]] = []
        self.gate = gate

    async def dispatch(self, command, params, *, invoke_id=None):
        self.calls.append((invoke_id, command, params))
        if self.gate is not None:
            await self.gate.wait()
        return {"ok": True, "payload": {"seen": len(self.calls)}}

    async def close(self) -> None:
        return None


async def _until(predicate) -> None:
    for _ in range(500):
        if predicate():
            return
        await asyncio.sleep(0.002)
    pytest.fail("condition was not met in time")


def _link(transport, tools, **kwargs) -> DeviceLink:
    return DeviceLink(
        {"vm_id": "vm-abc", "vm_auth_token": "VM_SECRET"},
        "homelink-abc123",
        transport=transport,
        tools=tools,
        display_name="test CLI",
        platform_name="linux",
        **kwargs,
    )


# --- exact framing -----------------------------------------------------------


def test_control_stream_request_bytes():
    frame = application_request(1, "POST", "/link-control", end_body=False)
    expected = uint(1, 1) + bytes_field(
        2, str_field(1, "POST") + str_field(2, "/link-control") + uint(5, 0)
    )
    assert frame == expected
    chunks = encode_service(0, frame, chunk_id=7)
    assert chunks == [
        uint(1, 7) + uint(2, 0) + uint(3, 1) + bytes_field(4, uint(1, 0) + bytes_field(2, frame))
    ]


def test_invoke_control_bytes():
    invoke = {
        "type": "req",
        "id": "inv-9",
        "method": "link.invoke",
        "command": "code.read",
        "params": {"path": "a.txt"},
        "timeout_ms": 5000,
    }
    raw = encode_control_message(invoke)
    body = json.dumps(invoke, ensure_ascii=False, separators=(",", ":")).encode()
    assert raw == struct.pack("<I", len(body)) + body
    wrapped = encode_service(0, body_chunk_frame(1, raw), chunk_id=9)[0]
    _id, index, count, record = decode_transport_frame(wrapped)
    assert (index, count) == (0, 1)
    assert decode_service(record)[0] == 0
    assert decode_service_frame(decode_service(record)[1])["body"] == raw


def test_register_and_result_control_bytes():
    register = {
        "type": "req",
        "id": "fixed-id",
        "method": "link.register",
        "params": {"node_id": "homelink-abc123", "commands_v2": {"code.read": {}}},
    }
    raw = encode_control_message(register)
    body = json.dumps(register, ensure_ascii=False, separators=(",", ":")).encode()
    assert raw == struct.pack("<I", len(body)) + body

    result = {"method": "link.result", "id": "inv-1", "ok": True, "payload": {"x": 1}}
    result_body = json.dumps(result, ensure_ascii=False, separators=(",", ":")).encode()
    assert encode_control_message(result) == struct.pack("<I", len(result_body)) + result_body


def test_register_invoke_and_result_over_control_stream():
    async def scenario() -> None:
        transport = FakeTransport()
        tools = CountingTools()
        link = _link(transport, tools)
        task = asyncio.create_task(link.connect_once())
        await _until(lambda: bool(link._register_id))
        transport.inbound.put_nowait(control_frame({"id": link._register_id}))
        await _until(lambda: link._registered.is_set())
        transport.inbound.put_nowait(
            control_frame(
                {
                    "type": "req",
                    "id": "inv-1",
                    "method": "link.invoke",
                    "command": "code.read",
                    "params": {"path": "a.txt"},
                    "timeout_ms": 5000,
                }
            )
        )
        await _until(
            lambda: any(
                m.get("method") == "link.result" for m in control_messages(transport.sent)
            )
        )
        messages = control_messages(transport.sent)

        register = messages[0]
        assert register["method"] == "link.register"
        params = register["params"]
        assert params["node_id"] == "homelink-abc123"
        assert params["platform"] == "linux"
        assert params["is_wakeup_supported"] is False
        assert set(params["commands_v2"]) >= {"code.read", "system.run", "shell.kill"}

        result = next(m for m in messages if m.get("method") == "link.result")
        assert result["id"] == "inv-1"
        assert result["ok"] is True
        assert result["payload"] == {"seen": 1}
        assert tools.calls[0][0] == "inv-1"
        assert transport.credentials == ("vm-abc", "VM_SECRET")
        if not task.done():
            task.cancel()
        with pytest.raises((asyncio.CancelledError, LinkError)):
            await task

    asyncio.run(scenario())


def test_duplicate_invoke_runs_once_and_answers_once():
    async def scenario() -> None:
        transport = FakeTransport()
        tools = CountingTools()
        link = _link(transport, tools)
        task = asyncio.create_task(link.connect_once())
        await _until(lambda: bool(link._register_id))
        transport.inbound.put_nowait(control_frame({"id": link._register_id}))
        await _until(lambda: link._registered.is_set())
        invoke = {
            "type": "req",
            "id": "inv-dup",
            "method": "link.invoke",
            "command": "code.read",
            "params": {},
        }
        transport.inbound.put_nowait(control_frame(invoke))
        transport.inbound.put_nowait(control_frame(invoke))
        await _until(lambda: len(tools.calls) >= 1)
        await asyncio.sleep(0.05)
        results = [m for m in control_messages(transport.sent) if m.get("method") == "link.result"]
        assert len(tools.calls) == 1
        assert len(results) == 1
        if not task.done():
            task.cancel()
        with pytest.raises((asyncio.CancelledError, LinkError)):
            await task

    asyncio.run(scenario())


def test_concurrency_cap_returns_busy_without_logging_params(caplog):
    secret = "SUPERSECRET_PARAM_VALUE"

    async def scenario() -> None:
        gate = asyncio.Event()
        transport = FakeTransport()
        tools = CountingTools(gate)
        link = _link(transport, tools, max_concurrency=1, max_queue=0)
        task = asyncio.create_task(link.connect_once())
        await _until(lambda: bool(link._register_id))
        transport.inbound.put_nowait(control_frame({"id": link._register_id}))
        await _until(lambda: link._registered.is_set())
        transport.inbound.put_nowait(
            control_frame(
                {
                    "id": "inv-1",
                    "method": "link.invoke",
                    "command": "system.run",
                    "params": {"command": secret},
                }
            )
        )
        await _until(lambda: len(tools.calls) == 1)
        transport.inbound.put_nowait(
            control_frame(
                {
                    "id": "inv-2",
                    "method": "link.invoke",
                    "command": "code.read",
                    "params": {"path": secret},
                }
            )
        )
        await _until(
            lambda: any(
                m.get("id") == "inv-2" and m.get("error") == "busy"
                for m in control_messages(transport.sent)
            )
        )
        gate.set()
        await asyncio.sleep(0.02)
        if not task.done():
            task.cancel()
        with pytest.raises((asyncio.CancelledError, LinkError)):
            await task

    with caplog.at_level(logging.DEBUG):
        asyncio.run(scenario())
    assert secret not in caplog.text


# --- transport with a fake websocket and fake Noise --------------------------


class FakeNoise:
    def __init__(self) -> None:
        self.handshake_finished = False
        self.written = 0

    def write_message(self, _payload: bytes) -> bytes:
        self.written += 1
        return f"m{self.written}".encode()

    def read_message(self, _data: bytes) -> bytes:
        self.handshake_finished = self.written >= 1
        return b""

    def encrypt(self, data: bytes) -> bytes:
        return b"ENC" + struct.pack(">I", len(data)) + bytes(data)

    def decrypt(self, data: bytes) -> bytes:
        assert bytes(data).startswith(b"ENC")
        return bytes(data)[7:]


class FakeWebSocket:
    def __init__(self, inbound: list[bytes] | None = None) -> None:
        self.inbound = list(inbound or [])
        self.sent: list[bytes] = []
        self.url = ""
        self.headers: dict[str, str] = {}
        self.closed = False

    def connect(self, url: str, **kwargs) -> None:
        self.url = url
        self.headers = dict(kwargs.get("headers") or {})

    def send_bytes(self, data: bytes, **kwargs) -> None:
        self.sent.append(bytes(data))

    def recv(self, timeout: float | None = None) -> tuple[bytes, int]:
        if self.inbound:
            return self.inbound.pop(0), 1
        raise TimeoutError()

    def close(self) -> None:
        self.closed = True


def test_transport_uses_bearer_header_and_encrypts_frames():
    socket = FakeWebSocket([b"msg2"])

    def factory(url, headers):
        socket.connect(url, headers=headers)
        return socket

    transport = DeviceTransport(socket_factory=factory, noise_factory=FakeNoise)
    asyncio.run(transport.connect("vm-abc", "VM_SECRET"))
    assert socket.url.endswith("wss://hatch.metaaivm.com/v1/noise?vm_id=vm-abc")
    assert socket.headers == {"Authorization": "Bearer VM_SECRET"}
    assert len(socket.sent) == 2  # handshake message 1 and 3

    asyncio.run(transport.send_frames([b"payload"]))
    assert socket.sent[-1] == b"ENC" + struct.pack(">I", len(b"payload")) + b"payload"

    transport_frame = encode_service(0, reset_frame(5), chunk_id=1)[0]
    socket.inbound.append(
        b"ENC" + struct.pack(">I", len(transport_frame)) + transport_frame
    )
    decoded = asyncio.run(transport.recv_frame())
    assert decoded is not None
    assert decoded["id"] == 5
    assert decoded["type"] == "reset"
    asyncio.run(transport.close())
    assert socket.closed


def test_default_noise_factory_needs_no_arguments():
    """DeviceTransport must create its own ephemeral private key."""
    from muse_cli_bridge.device.link import DeviceTransport

    transport = DeviceTransport()
    noise = transport._noise_factory()
    assert hasattr(noise, "write_message") and hasattr(noise, "read_message")


def test_decode_service_accepts_response_envelope():
    """Gateway responses wrap the service frame in field 1, requests in field 2."""
    from muse_cli_bridge.device.framing import bytes_field, decode_service, uint

    request = uint(1, 0) + bytes_field(2, b"frame")
    assert decode_service(request) == (0, b"frame")
    frame = uint(1, 1) + bytes_field(3, b"resp")
    response = bytes_field(1, frame)
    assert decode_service(response) == (0, frame)
