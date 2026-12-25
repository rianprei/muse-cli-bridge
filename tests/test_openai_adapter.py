"""Tests for the OpenAI protocol adapter and HTTP server (Task 4)."""

from __future__ import annotations

import asyncio
import json
from collections.abc import AsyncIterator

import pytest
from httpx import ASGITransport, AsyncClient
from muse_cli_bridge.models import ChatRequest, Chunk


class RaisingRouter:
    """Async-generator router that raises a BridgeError on first iteration."""

    def __init__(self, exc: Exception) -> None:
        self.exc = exc

    async def stream(self, req: ChatRequest) -> AsyncIterator[Chunk]:
        raise self.exc
        yield Chunk(kind="final")  # pragma: no cover - keeps an async generator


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


def _chunks(*texts: str) -> AsyncIterator[Chunk]:
    async def gen() -> AsyncIterator[Chunk]:
        for text in texts:
            yield Chunk(kind="text_delta", text=text)
        yield Chunk(kind="final")

    return gen()


# ---------------------------------------------------------------------------
# Adapter tests (Step 1)
# ---------------------------------------------------------------------------


async def test_sse_frames_and_done():
    from muse_cli_bridge.adapters.openai import to_openai_sse

    frames = [f async for f in to_openai_sse(_chunks("a", "b"), model="muse")]
    assert frames[0].startswith("data: ") and frames[-1] == "data: [DONE]\n\n"
    assert '"content":"a"' in frames[0].replace(" ", "")


def test_build_chat_request_maps_messages_and_tools():
    from muse_cli_bridge.adapters.openai import build_chat_request

    req = build_chat_request(
        {"messages": [{"role": "user", "content": "x"}], "tools": [{"type": "function"}]}
    )
    assert req.messages[0]["content"] == "x" and req.tools[0]["type"] == "function"


async def test_sse_maps_every_chunk_kind():
    from muse_cli_bridge.adapters.openai import to_openai_sse

    async def mixed() -> AsyncIterator[Chunk]:
        yield Chunk(kind="text_delta", text="hi")
        yield Chunk(kind="tool_call", data={"id": "call_1", "function": {"name": "f"}})
        yield Chunk(kind="usage", data={"prompt_tokens": 2, "completion_tokens": 1})
        yield Chunk(kind="final")
        yield Chunk(kind="error")

    frames = [f async for f in to_openai_sse(mixed(), model="muse")]
    payloads = [json.loads(f.removeprefix("data: ").strip()) for f in frames[:-1]]
    assert frames[-1] == "data: [DONE]\n\n"
    assert payloads[0]["choices"][0]["delta"]["content"] == "hi"
    assert payloads[1]["choices"][0]["delta"]["tool_calls"] == [
        {"id": "call_1", "function": {"name": "f"}, "index": 0, "type": "function"}
    ]
    assert payloads[2]["usage"] == {"prompt_tokens": 2, "completion_tokens": 1}
    assert payloads[3]["choices"][0]["finish_reason"] == "tool_calls"
    assert payloads[4]["error"]["type"] == "server_error"


async def test_streamed_tool_calls_are_openai_valid():
    from muse_cli_bridge.adapters.openai import to_openai_sse

    async def tool_stream() -> AsyncIterator[Chunk]:
        yield Chunk(kind="tool_call", data={"id": "a", "function": {"name": "f"}})
        # Engine-supplied index must win; the next unindexed fragment continues
        # sequentially from it.
        yield Chunk(kind="tool_call", data={"index": 4, "function": {"name": "g"}})
        yield Chunk(kind="tool_call", data={"function": {"name": "h"}})
        yield Chunk(kind="final")

    frames = [f async for f in to_openai_sse(tool_stream(), model="muse")]
    calls = [
        call
        for f in frames[:-1]
        for call in json.loads(f.removeprefix("data: ").strip())["choices"][0]["delta"].get(
            "tool_calls", []
        )
    ]
    assert len(calls) == 3
    assert [c["index"] for c in calls] == [0, 4, 5]
    assert all(c["type"] == "function" for c in calls)
    assert all("index" in c and "type" in c for c in calls)
    assert calls[0]["id"] == "a"  # untouched engine fields survive normalization


async def test_final_finish_reason_depends_on_tool_calls():
    from muse_cli_bridge.adapters.openai import to_openai_sse

    async def plain() -> AsyncIterator[Chunk]:
        yield Chunk(kind="text_delta", text="hi")
        yield Chunk(kind="final")

    async def with_tools() -> AsyncIterator[Chunk]:
        yield Chunk(kind="tool_call", data={"function": {"name": "f"}})
        yield Chunk(kind="final")

    plain_frames = [f async for f in to_openai_sse(plain(), model="muse")]
    tool_frames = [f async for f in to_openai_sse(with_tools(), model="muse")]

    def final_frame(frames: list[str]) -> dict:
        return json.loads(frames[-2].removeprefix("data: ").strip())

    assert final_frame(plain_frames)["choices"][0]["finish_reason"] == "stop"
    assert final_frame(tool_frames)["choices"][0]["finish_reason"] == "tool_calls"


async def test_error_frame_never_echoes_chunk_data():
    from muse_cli_bridge.adapters.openai import to_openai_sse

    secret = "hatch_sess=SUPERSECRET"

    async def leaking() -> AsyncIterator[Chunk]:
        yield Chunk(kind="error", data={"message": secret, "cookie": secret})

    frames = [f async for f in to_openai_sse(leaking(), model="muse")]
    assert secret not in "".join(frames)
    assert json.loads(frames[0].removeprefix("data: ").strip())["error"]["type"] == "server_error"


def test_build_chat_request_defaults():
    from muse_cli_bridge.adapters.openai import build_chat_request

    req = build_chat_request({})
    assert req.messages == []
    assert req.tools is None
    assert req.stream is True
    assert req.model is None


# ---------------------------------------------------------------------------
# Server tests (Step 4)
# ---------------------------------------------------------------------------


async def test_chat_completions_uses_router_and_streams():
    from muse_cli_bridge.server import create_app

    app = create_app(FakeRouter())
    async with AsyncClient(transport=ASGITransport(app=app), base_url="http://test") as c:
        r = await c.post(
            "/v1/chat/completions",
            json={"messages": [{"role": "user", "content": "hi"}], "stream": False},
        )
    assert r.status_code == 200 and r.json()["choices"][0]["message"]["content"] == "fake"


async def test_models_endpoint():
    from muse_cli_bridge.server import create_app

    app = create_app(FakeRouter())
    async with AsyncClient(transport=ASGITransport(app=app), base_url="http://test") as c:
        r = await c.get("/v1/models")
    assert r.status_code == 200
    body = r.json()
    assert body["object"] == "list" and body["data"]
    assert all("id" in m for m in body["data"])


async def test_chat_completions_stream_true_emits_sse():
    from muse_cli_bridge.server import create_app

    app = create_app(FakeRouter())
    async with AsyncClient(transport=ASGITransport(app=app), base_url="http://test") as c:
        r = await c.post(
            "/v1/chat/completions",
            json={"messages": [{"role": "user", "content": "hi"}], "stream": True},
        )
    assert r.status_code == 200
    assert "text/event-stream" in r.headers["content-type"]
    assert '"content":"fake"' in r.text.replace(" ", "")
    assert r.text.rstrip().endswith("data: [DONE]")


# ---------------------------------------------------------------------------
# Error mapping (round-1 review fixes)
# ---------------------------------------------------------------------------


@pytest.mark.parametrize("status", [503, 502])
async def test_bridge_error_status_propagates(status):
    from muse_cli_bridge.errors import BridgeError
    from muse_cli_bridge.server import create_app

    app = create_app(RaisingRouter(BridgeError("boom", status_code=status)))
    async with AsyncClient(transport=ASGITransport(app=app), base_url="http://test") as c:
        r = await c.post(
            "/v1/chat/completions",
            json={"messages": [{"role": "user", "content": "hi"}], "stream": False},
        )
    assert r.status_code == status


async def test_bridge_error_message_never_leaks_secret():
    from muse_cli_bridge.errors import BridgeError
    from muse_cli_bridge.server import create_app

    secret = "hatch_sess=SUPERSECRET"
    for stream in (False, True):
        app = create_app(
            RaisingRouter(BridgeError(f"upstream said {secret}", status_code=503))
        )
        async with AsyncClient(transport=ASGITransport(app=app), base_url="http://test") as c:
            r = await c.post(
                "/v1/chat/completions",
                json={"messages": [{"role": "user", "content": "hi"}], "stream": stream},
            )
        assert secret not in r.text
        assert "authentication required" in r.text


# ---------------------------------------------------------------------------
# Disconnect / cancellation (Step 6, Review Focus)
# ---------------------------------------------------------------------------


class FakeEngine:
    """Records cancellation both on generator close and on ``close()``."""

    def __init__(self) -> None:
        self.cancelled = False

    async def chat(self, req: ChatRequest) -> AsyncIterator[Chunk]:
        try:
            yield Chunk(kind="text_delta", text="fake")
            # Stall mid-generation, as a live subprocess would.
            await asyncio.Event().wait()
        finally:
            self.cancelled = True

    async def close(self) -> None:
        self.cancelled = True


class EngineBackedRouter:
    """Router whose stream generator closes its engine in a ``finally``."""

    def __init__(self, engine: FakeEngine) -> None:
        self.engine = engine

    async def stream(self, req: ChatRequest) -> AsyncIterator[Chunk]:
        try:
            async for chunk in self.engine.chat(req):
                yield chunk
        finally:
            await self.engine.close()


async def test_disconnect_cancels_engine():
    from muse_cli_bridge.server import create_app, streaming_response

    fake = FakeEngine()
    app = create_app(EngineBackedRouter(fake))
    req = ChatRequest(messages=[{"role": "user", "content": "hi"}], stream=True)
    chunks = app.state.router.stream(req)
    response = streaming_response(chunks, model="muse")

    iterator = response.body_iterator
    first = await asyncio.wait_for(anext(iterator), timeout=1)
    assert '"content":"fake"' in first.replace(" ", "")
    assert fake.cancelled is False  # still generating

    # Simulate the client disconnecting: close the response's async iterator.
    await iterator.aclose()
    assert fake.cancelled is True
