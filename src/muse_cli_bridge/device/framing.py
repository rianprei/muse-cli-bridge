"""Wire framing for the Muse device link.

The device gateway multiplexes HTTP-like requests over a Noise XX channel using
a small protobuf-compatible encoding (the one observed in the web app and
documented by the vendored ``muser_noise.js`` reference):

* a *transport frame* is ``uint(1, id) uint(2, index) uint(3, count)
  bytes(4, chunk)`` encrypted as one Noise transport message;
* one *record* is ``uint(1, service) bytes(2, frame)`` split into chunks of at
  most 65489 bytes (all device traffic uses ``service = 0``);
* a *service frame* is ``uint(1, stream_id) bytes(2, request)`` or
  ``uint(1, stream_id) bytes(4, body_chunk)``;
* control-stream messages are length-prefixed JSON carried as body chunks.

Everything in this module is pure: no network, no Noise state, no secrets. That
makes the exact bytes testable offline. Errors are fixed, content-free codes.
"""

from __future__ import annotations

import json
import os
import struct
from collections import OrderedDict
from typing import Any

# A Noise transport message is at most 65535 bytes with a 16-byte GCM tag, so
# one chunk of plaintext cannot exceed 65519; the reference uses 65489.
MAX_CHUNK_BYTES = 65489
MAX_CHUNKS = 256
MAX_OUTBOUND_MESSAGE = 256 * 1024
MAX_INBOUND_MESSAGE = 4 * 1024 * 1024
MAX_ASSEMBLY_TOTAL = 32 * 1024 * 1024
MAX_ASSEMBLY_RECORDS = 64
_U64 = (1 << 64) - 1


class FrameError(ValueError):
    """A framing/validation failure. ``code`` is always a fixed safe token."""

    def __init__(self, code: str) -> None:
        super().__init__(code)
        self.code = code


def _field(number: int) -> None:
    if not isinstance(number, int) or isinstance(number, bool) or not 1 <= number <= 1 << 28:
        raise FrameError("invalid_field")


def varint(value: int) -> bytes:
    """Encode an unsigned 64-bit integer the way the gateway does."""
    if isinstance(value, bool) or not isinstance(value, int):
        raise FrameError("invalid_varint")
    remaining = value & _U64
    out = bytearray()
    while True:
        part = remaining & 0x7F
        remaining >>= 7
        out.append(part | (0x80 if remaining else 0))
        if not remaining:
            return bytes(out)


def uint(field: int, value: int) -> bytes:
    """Wire-type-0 (varint) field."""
    _field(field)
    return varint(field << 3) + varint(value)


def bytes_field(field: int, value: bytes) -> bytes:
    """Wire-type-2 (length-delimited) field."""
    _field(field)
    data = bytes(value)
    return varint((field << 3) | 2) + varint(len(data)) + data


def str_field(field: int, value: str) -> bytes:
    """UTF-8 length-delimited field."""
    if not isinstance(value, str):
        raise FrameError("invalid_string")
    return bytes_field(field, value.encode("utf-8"))


def read_varint(data: bytes, pos: int) -> tuple[int, int]:
    """Return ``(value, new_pos)``; reject truncation and overlong encodings."""
    result = 0
    for shift in range(0, 70, 7):
        if pos >= len(data):
            raise FrameError("truncated_frame")
        byte = data[pos]
        pos += 1
        result |= (byte & 0x7F) << shift
        if not byte & 0x80:
            return result, pos
    raise FrameError("invalid_varint")


def fields(data: bytes) -> dict[int, list[int | bytes]]:
    """Decode a protobuf-ish byte string into repeated fields."""
    out: dict[int, list[int | bytes]] = {}
    pos = 0
    while pos < len(data):
        tag, pos = read_varint(data, pos)
        number, wire = tag >> 3, tag & 7
        if not number:
            raise FrameError("invalid_field")
        if wire == 0:
            value: int | bytes
            value, pos = read_varint(data, pos)
        elif wire == 2:
            length, pos = read_varint(data, pos)
            if length > len(data) - pos:
                raise FrameError("truncated_frame")
            value = data[pos : pos + length]
            pos += length
        elif wire in (1, 5):
            length = 8 if wire == 1 else 4
            if length > len(data) - pos:
                raise FrameError("truncated_frame")
            value = data[pos : pos + length]
            pos += length
        else:
            raise FrameError("unsupported_wire_type")
        out.setdefault(number, []).append(value)
    return out


def first(parsed: dict[int, list[int | bytes]], number: int, default: Any = None) -> Any:
    """First occurrence of a decoded field (or ``default``)."""
    values = parsed.get(number)
    return values[0] if values else default


def as_int(value: Any, default: int = 0) -> int:
    """Coerce a decoded field to int without ever raising on hostile bytes."""
    if isinstance(value, int) and not isinstance(value, bool):
        return value
    if isinstance(value, bytes) and len(value) <= 8:
        return int.from_bytes(value, "big")
    return default


# --- transport frames --------------------------------------------------------


def encode_transport_frame(chunk_id: int, index: int, count: int, chunk: bytes) -> bytes:
    """One Noise-transport plaintext frame."""
    if not 0 <= index < count or count < 1 or count > MAX_CHUNKS:
        raise FrameError("invalid_frame")
    if len(chunk) > MAX_CHUNK_BYTES:
        raise FrameError("chunk_too_large")
    return (
        uint(1, chunk_id)
        + uint(2, index)
        + uint(3, count)
        + bytes_field(4, chunk)
    )


def decode_transport_frame(data: bytes) -> tuple[int, int, int, bytes]:
    """Inverse of :func:`encode_transport_frame`."""
    parsed = fields(data)
    chunk_id = as_int(first(parsed, 1, 0))
    index = as_int(first(parsed, 2, 0))
    count = as_int(first(parsed, 3, 1))
    payload = first(parsed, 4, b"")
    payload = bytes(payload) if isinstance(payload, bytes) else b""
    if not 0 <= index < count or count < 1 or count > MAX_CHUNKS:
        raise FrameError("invalid_frame")
    if len(payload) > MAX_CHUNK_BYTES:
        raise FrameError("chunk_too_large")
    return chunk_id, index, count, payload


def new_chunk_id() -> int:
    """Random 64-bit id (the reference reads 8 bytes as little-endian u64)."""
    return int.from_bytes(os.urandom(8), "little")


def encode_service(
    service: int, frame: bytes, *, chunk_id: int | None = None
) -> list[bytes]:
    """Wrap a service frame into Noise transport plaintext chunks."""
    if not isinstance(service, int) or isinstance(service, bool) or service < 0:
        raise FrameError("invalid_service")
    record = uint(1, service) + bytes_field(2, bytes(frame))
    if len(record) > MAX_CHUNK_BYTES * MAX_CHUNKS:
        raise FrameError("record_too_large")
    count = max(1, (len(record) + MAX_CHUNK_BYTES - 1) // MAX_CHUNK_BYTES)
    ident = new_chunk_id() if chunk_id is None else int(chunk_id) & _U64
    return [
        encode_transport_frame(
            ident, index, count, record[index * MAX_CHUNK_BYTES : (index + 1) * MAX_CHUNK_BYTES]
        )
        for index in range(count)
    ]


def decode_service(data: bytes) -> tuple[int, bytes]:
    """Return ``(service, frame)`` from one reassembled record.

    Requests wrap the service frame in field 2 (``ServiceRequest.payload``);
    responses wrap it in field 1 (``ServiceResponse.payload``).
    """
    parsed = fields(data)
    request = first(parsed, 2, b"")
    if isinstance(request, bytes) and request:
        return as_int(first(parsed, 1, 0)), bytes(request)
    response = first(parsed, 1, b"")
    if isinstance(response, bytes) and response:
        try:
            nested = fields(response)
        except FrameError:
            nested = {}
        if {2, 3, 4, 5} & set(nested):
            return 0, bytes(response)
    return 0, b""


class FrameAssembler:
    """Bounded reassembly of interleaved, retransmitted transport frames."""

    def __init__(self) -> None:
        self._records: OrderedDict[int, dict[str, Any]] = OrderedDict()

    def feed(self, data: bytes) -> bytes | None:
        """Buffer one frame; return the joined record once complete."""
        chunk_id, index, count, payload = decode_transport_frame(data)
        record = self._records.get(chunk_id)
        if record is None:
            while len(self._records) >= MAX_ASSEMBLY_RECORDS:
                self._records.popitem(last=False)
            record = {"count": count, "parts": {}, "size": 0}
            self._records[chunk_id] = record
        if record["count"] != count:
            self._records.pop(chunk_id, None)
            return None
        prior = record["parts"].get(index)
        if prior is not None:
            if prior != payload:
                self._drop(chunk_id)
            return None
        total = sum(item["size"] for item in self._records.values())
        while total + len(payload) > MAX_ASSEMBLY_TOTAL and len(self._records) > 1:
            _, oldest = self._records.popitem(last=False)
            total -= oldest["size"]
        record["parts"][index] = payload
        record["size"] += len(payload)
        if record["size"] > MAX_INBOUND_MESSAGE:
            self._drop(chunk_id)
        if len(record["parts"]) < count:
            return None
        self._records.pop(chunk_id, None)
        return b"".join(record["parts"][i] for i in range(count))

    def _drop(self, chunk_id: int) -> None:
        self._records.pop(chunk_id, None)
        raise FrameError("invalid_frame")

    def clear(self) -> None:
        self._records.clear()


# --- service / control frames ------------------------------------------------


def application_request(
    stream_id: int,
    verb: str,
    path: str,
    body: bytes = b"",
    headers: tuple[tuple[str, str], ...] = (),
    *,
    end_body: bool = True,
) -> bytes:
    """Build a service frame carrying an HTTP-like request."""
    request = str_field(1, verb) + str_field(2, path)
    for key, value in headers:
        request += bytes_field(3, str_field(1, key) + str_field(2, value))
    if body:
        request += bytes_field(4, bytes(body))
    request += uint(5, 1 if end_body else 0)
    return uint(1, stream_id) + bytes_field(2, request)


def body_chunk_frame(stream_id: int, body: bytes, *, end_body: bool = False) -> bytes:
    """Build a service frame carrying a chunk of a request/response body."""
    chunk = bytes_field(1, bytes(body)) + uint(2, 1 if end_body else 0)
    return uint(1, stream_id) + bytes_field(4, chunk)


def reset_frame(stream_id: int, code: int = 1, message: str = "Cancelled") -> bytes:
    """Build a stream reset frame."""
    return uint(1, stream_id) + bytes_field(
        5, uint(1, code) + str_field(2, message)
    )


def decode_service_frame(data: bytes) -> dict[str, Any]:
    """Decode one service frame into a small, shape-checked dict."""
    parsed = fields(data)
    stream_id = as_int(first(parsed, 1, 0))
    response = first(parsed, 3)
    if isinstance(response, bytes):
        resp = fields(response)
        resp_headers = []
        for item in resp.get(2, []):
            if not isinstance(item, bytes):
                continue
            header = fields(item)
            key = first(header, 1, b"")
            value = first(header, 2, b"")
            if isinstance(key, bytes) and isinstance(value, bytes):
                resp_headers.append(
                    (key.decode("utf-8", "replace"), value.decode("utf-8", "replace"))
                )
        body = first(resp, 3, b"")
        return {
            "id": stream_id,
            "type": "response",
            "status": as_int(first(resp, 1, 0)),
            "headers": resp_headers,
            "body": bytes(body) if isinstance(body, bytes) else b"",
            "end": as_int(first(resp, 4, 0)) == 1,
        }
    request = first(parsed, 2)
    if isinstance(request, bytes):
        req = fields(request)
        raw_headers = req.get(3, [])
        headers: list[tuple[str, str]] = []
        for item in raw_headers:
            if not isinstance(item, bytes):
                continue
            header = fields(item)
            key = first(header, 1, b"")
            value = first(header, 2, b"")
            if isinstance(key, bytes) and isinstance(value, bytes):
                headers.append((key.decode("utf-8", "replace"), value.decode("utf-8", "replace")))
        body = first(req, 4, b"")
        return {
            "id": stream_id,
            "type": "request",
            "verb": first(req, 1, b"").decode("utf-8", "replace")
            if isinstance(first(req, 1), bytes)
            else "",
            "path": first(req, 2, b"").decode("utf-8", "replace")
            if isinstance(first(req, 2), bytes)
            else "",
            "headers": headers,
            "body": bytes(body) if isinstance(body, bytes) else b"",
            "end": as_int(first(req, 5, 0)) == 1,
        }
    body_chunk = first(parsed, 4)
    if isinstance(body_chunk, bytes):
        chunk = fields(body_chunk)
        body = first(chunk, 1, b"")
        return {
            "id": stream_id,
            "type": "body",
            "body": bytes(body) if isinstance(body, bytes) else b"",
            "end": as_int(first(chunk, 2, 0)) == 1,
        }
    if 5 in parsed:
        return {"id": stream_id, "type": "reset"}
    raise FrameError("unexpected_frame")


# --- control-stream JSON messages -------------------------------------------


def encode_control_message(message: dict[str, Any]) -> bytes:
    """Length-prefixed (little-endian uint32) JSON control message."""
    if not isinstance(message, dict):
        raise FrameError("outbound_invalid")
    try:
        raw = json.dumps(message, ensure_ascii=False, separators=(",", ":")).encode("utf-8")
    except (TypeError, ValueError):
        raise FrameError("outbound_invalid") from None
    if len(raw) > MAX_OUTBOUND_MESSAGE:
        raise FrameError("outbound_too_large")
    return struct.pack("<I", len(raw)) + raw


class ControlMessageDecoder:
    """Incremental decoder for the 4-byte-length-prefixed control stream."""

    def __init__(self, limit: int = MAX_INBOUND_MESSAGE) -> None:
        self.limit = limit
        self._buffer = bytearray()

    def feed(self, data: bytes) -> list[dict[str, Any]]:
        self._buffer.extend(bytes(data))
        messages: list[dict[str, Any]] = []
        while len(self._buffer) >= 4:
            length = struct.unpack_from("<I", self._buffer, 0)[0]
            if length > self.limit:
                raise FrameError("inbound_too_large")
            if len(self._buffer) < length + 4:
                break
            raw = bytes(self._buffer[4 : 4 + length])
            del self._buffer[: 4 + length]
            if not raw:
                continue
            try:
                message = json.loads(raw.decode("utf-8"))
            except (UnicodeError, ValueError):
                raise FrameError("protocol_error") from None
            if not isinstance(message, dict):
                raise FrameError("protocol_error")
            messages.append(message)
        if len(self._buffer) > self.limit + 4:
            raise FrameError("inbound_too_large")
        return messages

    def clear(self) -> None:
        self._buffer.clear()


def safe_error_code(value: Any) -> str:
    """Reduce a tool error to a short fixed-shape code (never free text)."""
    if isinstance(value, str) and 0 < len(value) <= 80:
        # Reject control/DEL directly: replacing them with spaces produced a
        # value the allowlist then rejected anyway. Unicode letters stay valid
        # exactly as before; no free text or control byte reaches a wire code.
        if all(char.isalnum() or char in "_-" for char in value):
            return value[:80]
    return "command_failed"


__all__ = [
    "ControlMessageDecoder",
    "FrameAssembler",
    "FrameError",
    "MAX_CHUNK_BYTES",
    "MAX_INBOUND_MESSAGE",
    "MAX_OUTBOUND_MESSAGE",
    "application_request",
    "as_int",
    "body_chunk_frame",
    "bytes_field",
    "decode_service",
    "decode_service_frame",
    "decode_transport_frame",
    "encode_control_message",
    "encode_service",
    "encode_transport_frame",
    "fields",
    "first",
    "new_chunk_id",
    "reset_frame",
    "safe_error_code",
    "str_field",
    "uint",
    "varint",
]
