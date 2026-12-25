"""Agent 15: offline framing edge cases (malformed JSON, size caps, unicode)."""

from __future__ import annotations

import struct

import pytest
from muse_cli_bridge.device import framing
from muse_cli_bridge.device.framing import (
    MAX_CHUNK_BYTES,
    MAX_OUTBOUND_MESSAGE,
    ControlMessageDecoder,
    FrameAssembler,
    FrameError,
    body_chunk_frame,
    bytes_field,
    decode_service_frame,
    decode_transport_frame,
    encode_control_message,
    encode_service,
    encode_transport_frame,
    fields,
    read_varint,
    safe_error_code,
    uint,
)

# --- malformed control JSON ---------------------------------------------------


@pytest.mark.parametrize(
    "raw",
    [
        b"{not json",
        b"\xff\xfe",
        b"[]",
        b'"a string"',
        b"null",
        b"123",
        b"true",
    ],
)
def test_malformed_control_json_uses_one_content_free_code(raw):
    decoder = ControlMessageDecoder()
    with pytest.raises(FrameError) as exc:
        decoder.feed(struct.pack("<I", len(raw)) + raw)
    assert exc.value.code == "protocol_error"
    assert str(exc.value) == "protocol_error"


def test_control_stream_reassembles_byte_by_byte_with_unicode():
    message = {"text": "olá 世界 🚀", "n": 3}
    raw = encode_control_message(message)
    decoder = ControlMessageDecoder()
    decoded: list[dict] = []
    for byte in raw:
        decoded.extend(decoder.feed(bytes([byte])))
    assert decoded == [message]


def test_control_decoder_skips_empty_message_and_bounds_stale_buffer():
    decoder = ControlMessageDecoder(limit=64)
    assert decoder.feed(struct.pack("<I", 0)) == []
    with pytest.raises(FrameError) as exc:
        decoder.feed(b"x" * 100)  # zero-length header, then an oversized tail
    assert exc.value.code == "inbound_too_large"
    decoder.clear()
    assert decoder.feed(encode_control_message({"ok": True})) == [{"ok": True}]


def test_control_decoder_rejects_declared_length_over_limit():
    decoder = ControlMessageDecoder(limit=64)
    with pytest.raises(FrameError) as exc:
        decoder.feed(struct.pack("<I", 65))
    assert exc.value.code == "inbound_too_large"


# --- oversized payloads -------------------------------------------------------


def test_outbound_control_message_rejects_oversize_and_unserializable():
    huge = {"blob": "x" * (MAX_OUTBOUND_MESSAGE + 1)}
    with pytest.raises(FrameError) as exc:
        encode_control_message(huge)
    assert exc.value.code == "outbound_too_large"
    with pytest.raises(FrameError) as exc:
        encode_control_message({"blob": {1, 2}})
    assert exc.value.code == "outbound_invalid"
    with pytest.raises(FrameError) as exc:
        encode_control_message(["not", "a", "dict"])
    assert exc.value.code == "outbound_invalid"


def test_transport_frame_rejects_oversized_chunk_and_bad_counts():
    with pytest.raises(FrameError) as exc:
        encode_transport_frame(1, 0, 1, b"x" * (MAX_CHUNK_BYTES + 1))
    assert exc.value.code == "chunk_too_large"
    with pytest.raises(FrameError) as exc:
        encode_transport_frame(1, 1, 1, b"x")
    assert exc.value.code == "invalid_frame"
    with pytest.raises(FrameError) as exc:
        encode_transport_frame(1, 0, framing.MAX_CHUNKS + 1, b"x")
    assert exc.value.code == "invalid_frame"
    # A caller-supplied id is masked to 64 bits, never rejected or trusted raw.
    masked = framing.encode_service(0, b"frame", chunk_id=(1 << 64) + 5)[0]
    assert decode_transport_frame(masked)[0] == 5


@pytest.mark.parametrize(
    ("raw", "code"),
    [
        (b"\x08", "truncated_frame"),
        (b"\x00", "invalid_field"),
        (b"\x0f", "unsupported_wire_type"),
        (b"\x0a\x05ab", "truncated_frame"),
        (b"\x08" + b"\x80" * 11 + b"\x00", "invalid_varint"),
        (b"\x0d\x01", "truncated_frame"),
    ],
)
def test_malformed_transport_fields_are_rejected(raw, code):
    with pytest.raises(FrameError) as exc:
        decode_transport_frame(raw)
    assert exc.value.code == code
    with pytest.raises(FrameError) as exc:
        fields(raw)
    assert exc.value.code == code


def test_read_varint_rejects_overlong_encoding():
    with pytest.raises(FrameError) as exc:
        read_varint(b"\x80" * 11, 0)
    assert exc.value.code == "invalid_varint"


def test_assembler_bounds_total_and_inbound_size(monkeypatch):
    monkeypatch.setattr(framing, "MAX_ASSEMBLY_TOTAL", 100)
    assembler = FrameAssembler()
    first = encode_transport_frame(1, 0, 2, b"a" * 60)
    second = encode_transport_frame(2, 0, 2, b"b" * 60)
    assert assembler.feed(first) is None
    assert assembler.feed(second) is None
    assert list(assembler._records) == [2]  # oldest incomplete record evicted

    monkeypatch.setattr(framing, "MAX_ASSEMBLY_TOTAL", 32 * 1024 * 1024)
    monkeypatch.setattr(framing, "MAX_INBOUND_MESSAGE", 100)
    with pytest.raises(FrameError) as exc:
        assembler.feed(encode_transport_frame(3, 0, 2, b"c" * 101))
    assert exc.value.code == "invalid_frame"
    assert 3 not in assembler._records


def test_assembler_detects_conflicting_retransmission_and_clears():
    assembler = FrameAssembler()
    assert assembler.feed(encode_transport_frame(7, 0, 2, b"one")) is None
    with pytest.raises(FrameError) as exc:
        assembler.feed(encode_transport_frame(7, 0, 2, b"two"))
    assert exc.value.code == "invalid_frame"
    assert assembler._records == {}

    assert assembler.feed(encode_transport_frame(8, 1, 2, b"B")) is None
    assert assembler.feed(encode_transport_frame(8, 0, 2, b"A")) == b"AB"
    assert assembler.feed(encode_transport_frame(9, 0, 1, b"C")) == b"C"
    assembler.clear()
    assert assembler._records == {}


# --- unicode and shape checks -------------------------------------------------


def test_unicode_control_prefix_counts_utf8_bytes_not_characters():
    message = {"text": "🚀é"}
    raw = encode_control_message(message)
    body = b'{"text":"\xf0\x9f\x9a\x80\xc3\xa9"}'
    assert raw == struct.pack("<I", len(body)) + body
    assert b"\\u" not in raw
    assert ControlMessageDecoder().feed(raw) == [message]


def test_service_frame_replaces_invalid_utf8_in_headers_and_verb():
    request = uint(1, 4) + bytes_field(
        2,
        bytes_field(1, b"\xffBAD")
        + bytes_field(2, b"/p\xfe")
        + bytes_field(3, bytes_field(1, b"X\xff") + bytes_field(2, b"v\xfe")),
    )
    decoded = decode_service_frame(request)
    assert decoded["id"] == 4
    assert decoded["verb"] == "\ufffdBAD"
    assert decoded["path"] == "/p\ufffd"
    assert decoded["headers"] == [("X\ufffd", "v\ufffd")]


def test_decode_service_frame_rejects_unknown_shape():
    with pytest.raises(FrameError) as exc:
        decode_service_frame(b"")
    assert exc.value.code == "unexpected_frame"


def test_encode_service_masks_large_chunk_ids_without_colliding():
    first = encode_service(0, body_chunk_frame(1, b"x"), chunk_id=1)[0]
    wrapped = encode_service(0, body_chunk_frame(1, b"x"), chunk_id=(1 << 64) + 1)[0]
    assert decode_transport_frame(first)[0] == decode_transport_frame(wrapped)[0] == 1


@pytest.mark.parametrize(
    ("value", "expected"),
    [
        ("ok_code-1", "ok_code-1"),
        ("x" * 80, "x" * 80),
        # Control chars become spaces, but spaces are outside the allowlist, so
        # these collapse to the generic code instead of a partially clean one.
        ("line\nbreak", "command_failed"),
        ("bad\x7fcode", "command_failed"),
        ("x" * 200, "command_failed"),
        ("ünïcøde", "ünïcøde"),
        ("🚀bad", "command_failed"),
        (42, "command_failed"),
        ("", "command_failed"),
    ],
)
def test_safe_error_code_is_fixed_shape(value, expected):
    assert safe_error_code(value) == expected
