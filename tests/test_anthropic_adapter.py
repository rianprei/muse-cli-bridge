"""Tests for the Anthropic Messages adapter and HTTP server (Task 5)."""

from __future__ import annotations

import json
from collections.abc import AsyncIterator

import pytest
from httpx import ASGITransport, AsyncClient
from muse_cli_bridge.models import ChatRequest, Chunk


class FakeRouter:
    """Minimal router with the exact Task 9 ``stream`` signature."""

    def __init__(self, chunks: list[Chunk] | None = None) -> None:
        self.chunks = chunks if chunks is not None else [
            Chunk(kind="text_delta", text="fake"),
            Chunk(kind="final"),
        ]
        self.seen: list[ChatRequest] = []

    async def stream(self, req: ChatRequest) -> AsyncIterator[Chunk]:
        self.seen.append(req)
        for chunk in self.chunks:
            yield chunk


class RaisingRouter:
    """Async-generator router that raises on first iteration."""

    def __init__(self, exc: Exception) -> None:
        self.exc = exc

    async def stream(self, req: ChatRequest) -> AsyncIterator[Chunk]:
        raise self.exc
        yield Chunk(kind="final")  # pragma: no cover - keeps an async generator


def _two_text_chunks() -> AsyncIterator[Chunk]:
    async def gen() -> AsyncIterator[Chunk]:
        yield Chunk(kind="text_delta", text="a")
        yield Chunk(kind="text_delta", text="b")
        yield Chunk(kind="final")

    return gen()


def _tool_call_stream() -> AsyncIterator[Chunk]:
    """One text delta followed by an OpenAI-shaped tool call, then final."""

    async def gen() -> AsyncIterator[Chunk]:
        yield Chunk(kind="text_delta", text="a")
        yield Chunk(kind="tool_call", data={
            "id": "call_1",
            "function": {"name": "f", "arguments": '{"x":1}'},
        })
        yield Chunk(kind="final")

    return gen()


# ---------------------------------------------------------------------------
# Adapter tests (Step 1)
# ---------------------------------------------------------------------------


async def test_anthropic_event_order():
    from muse_cli_bridge.adapters.anthropic import to_anthropic_sse

    frames = [f async for f in to_anthropic_sse(_two_text_chunks(), model="muse")]
    events = [json.loads(f.removeprefix("data: ").strip()) for f in frames]
    assert [e["type"] for e in events] == [
        "message_start", "content_block_start", "content_block_delta", "content_block_delta",
        "content_block_stop", "message_delta", "message_stop"]


def test_system_becomes_first_message():
    from muse_cli_bridge.adapters.anthropic import build_anthropic_request

    req = build_anthropic_request({"system": "be brief", "messages": [{"role": "user", "content": "x"}]})
    assert req.messages[0] == {"role": "system", "content": "be brief"}


async def test_anthropic_delta_shape_and_frames():
    from muse_cli_bridge.adapters.anthropic import to_anthropic_sse

    frames = [f async for f in to_anthropic_sse(_two_text_chunks(), model="muse")]
    assert all(f.startswith("data: ") and f.endswith("\n\n") for f in frames)
    events = [json.loads(f.removeprefix("data: ").strip()) for f in frames]

    assert events[0]["message"]["role"] == "assistant"
    assert events[0]["message"]["model"] == "muse"
    # The text block is opened before any delta and every text frame uses index 0.
    assert events[1] == {"type": "content_block_start", "index": 0,
                         "content_block": {"type": "text", "text": ""}}
    assert [e["delta"]["type"] for e in events[2:4]] == ["text_delta", "text_delta"]
    assert [e["delta"]["text"] for e in events[2:4]] == ["a", "b"]
    assert all(e["index"] == 0 for e in events[1:5])
    assert events[4] == {"type": "content_block_stop", "index": 0}
    assert events[5]["delta"]["stop_reason"] == "end_turn"
    assert events[6] == {"type": "message_stop"}


async def test_anthropic_streaming_tool_use_event_sequence():
    """tool_call chunks become a full tool_use block and flip stop_reason."""
    from muse_cli_bridge.adapters.anthropic import to_anthropic_sse

    frames = [f async for f in to_anthropic_sse(_tool_call_stream(), model="muse")]
    assert all(f.startswith("data: ") and f.endswith("\n\n") for f in frames)
    events = [json.loads(f.removeprefix("data: ").strip()) for f in frames]

    assert [e["type"] for e in events] == [
        "message_start",
        "content_block_start",   # text block, index 0
        "content_block_delta",   # text delta
        "content_block_stop",    # text block closed before tool block
        "content_block_start",   # tool_use block, index 1
        "content_block_delta",   # input_json_delta
        "content_block_stop",    # tool block closed
        "message_delta",
        "message_stop",
    ]
    # Text block stays consistently at index 0.
    assert events[1] == {"type": "content_block_start", "index": 0,
                         "content_block": {"type": "text", "text": ""}}
    assert events[2] == {"type": "content_block_delta", "index": 0,
                         "delta": {"type": "text_delta", "text": "a"}}
    assert events[3] == {"type": "content_block_stop", "index": 0}

    # Tool block uses a distinct index (1) with the required shapes.
    assert events[4] == {"type": "content_block_start", "index": 1, "content_block": {
        "type": "tool_use", "id": "call_1", "name": "f", "input": {},
    }}
    assert events[5] == {"type": "content_block_delta", "index": 1, "delta": {
        "type": "input_json_delta", "partial_json": '{"x":1}',
    }}
    assert events[6] == {"type": "content_block_stop", "index": 1}

    assert [e["delta"]["type"] for e in events if e["type"] == "content_block_delta"] == [
        "text_delta", "input_json_delta",
    ]
    assert events[7]["delta"]["stop_reason"] == "tool_use"
    assert events[8] == {"type": "message_stop"}


def test_build_anthropic_request_defaults():
    from muse_cli_bridge.adapters.anthropic import build_anthropic_request

    req = build_anthropic_request({})
    assert req.messages == []
    assert req.model is None
    assert req.tools is None
    # Anthropic's ``stream`` defaults to false, so the route returns JSON.
    assert req.stream is False


async def test_anthropic_stream_never_echoes_error_secret():
    from muse_cli_bridge.adapters.anthropic import to_anthropic_sse

    secret = "hatch_sess=SUPERSECRET"

    async def leaking() -> AsyncIterator[Chunk]:
        yield Chunk(kind="error", text=secret, data={"message": secret})

    frames = [f async for f in to_anthropic_sse(leaking(), model="muse")]
    assert secret not in "".join(frames)


# ---------------------------------------------------------------------------
# Server tests (Step 5)
# ---------------------------------------------------------------------------


async def test_messages_endpoint_non_streaming():
    from muse_cli_bridge.server import create_app

    app = create_app(FakeRouter())
    async with AsyncClient(transport=ASGITransport(app=app), base_url="http://test") as c:
        r = await c.post(
            "/v1/messages",
            json={"model": "muse", "max_tokens": 16, "messages": [{"role": "user", "content": "x"}]},
        )
    assert r.status_code == 200
    body = r.json()
    assert body["content"][0]["text"] == "fake"
    assert body["role"] == "assistant"
    assert body["stop_reason"] == "end_turn"


async def test_messages_endpoint_streaming_emits_sse():
    from muse_cli_bridge.server import create_app

    app = create_app(FakeRouter())
    async with AsyncClient(transport=ASGITransport(app=app), base_url="http://test") as c:
        r = await c.post(
            "/v1/messages",
            json={"model": "muse", "max_tokens": 16, "stream": True, "messages": [{"role": "user", "content": "x"}]},
        )
    assert r.status_code == 200
    assert "text/event-stream" in r.headers["content-type"]
    events = [json.loads(line.removeprefix("data: ")) for line in r.text.splitlines() if line.startswith("data: ")]
    assert events[0]["type"] == "message_start"
    assert events[-1]["type"] == "message_stop"


@pytest.mark.parametrize("status,expected", [(503, "authentication required"), (502, "all engines failed")])
async def test_messages_bridge_error_status_and_safe_message(status, expected):
    from muse_cli_bridge.errors import BridgeError
    from muse_cli_bridge.server import create_app

    app = create_app(RaisingRouter(BridgeError("boom", status_code=status)))
    async with AsyncClient(transport=ASGITransport(app=app), base_url="http://test") as c:
        r = await c.post(
            "/v1/messages",
            json={"model": "muse", "max_tokens": 16, "messages": [{"role": "user", "content": "x"}]},
        )
    assert r.status_code == status
    assert expected in r.text


async def test_messages_bridge_error_message_never_leaks_secret():
    """Regression: a BridgeError message with a fake secret must not reach the client."""
    from muse_cli_bridge.errors import BridgeError
    from muse_cli_bridge.server import create_app

    secret = "hatch_sess=SUPERSECRET"
    app = create_app(RaisingRouter(BridgeError(f"upstream said {secret}", status_code=503)))
    async with AsyncClient(transport=ASGITransport(app=app), base_url="http://test") as c:
        r = await c.post(
            "/v1/messages",
            json={"model": "muse", "max_tokens": 16, "messages": [{"role": "user", "content": "x"}]},
        )
    assert secret not in r.text
    assert "authentication required" in r.text
