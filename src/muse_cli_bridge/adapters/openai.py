"""OpenAI Chat Completions adapter.

Maps the engine-agnostic :class:`~muse_cli_bridge.models.Chunk` stream onto
OpenAI-shaped JSON frames. Every frame is one SSE ``data: {json}\\n\\n`` record,
terminated by ``data: [DONE]\\n\\n``.

No credential value ever reaches an error frame: engine error details are
replaced by a fixed, secret-free message.
"""

from __future__ import annotations

import json
import time
import uuid
from collections.abc import AsyncIterator
from typing import Any

from ..models import ChatRequest, Chunk

_GENERIC_ERROR = "engine error"


def _valid_tool_call(item: Any, index: int) -> dict[str, Any]:
    """Add the fields OpenAI requires to one tool-call fragment."""
    call = dict(item) if isinstance(item, dict) else {}
    call["index"] = index
    call["type"] = "function"
    return call


def build_chat_request(body: dict[str, Any]) -> ChatRequest:
    """Translate an OpenAI request body into the bridge's ``ChatRequest``."""
    tools = body.get("tools")
    return ChatRequest(
        messages=list(body.get("messages") or []),
        model=body.get("model"),
        stream=bool(body.get("stream", True)),
        tools=list(tools) if tools is not None else None,
        engine=body.get("engine"),
        workspace=body.get("workspace"),
    )


def to_openai_sse(chunks: AsyncIterator[Chunk], *, model: str) -> AsyncIterator[str]:
    """Yield OpenAI chat-completion SSE frames for *chunks*, then ``[DONE]``.

    The source iterator is always closed, including on early client disconnect,
    so the router can signal its engine to stop generating.
    """
    completion_id = "chatcmpl-" + uuid.uuid4().hex[:24]
    created = int(time.time())

    def frame(payload: dict[str, Any]) -> str:
        data = json.dumps(payload, ensure_ascii=False, separators=(",", ":"))
        return f"data: {data}\n\n"

    def chunk_frame(
        delta: dict[str, Any] | None = None,
        finish: str | None = None,
        usage: dict[str, Any] | None = None,
    ) -> dict[str, Any]:
        payload: dict[str, Any] = {
            "id": completion_id,
            "object": "chat.completion.chunk",
            "created": created,
            "model": model,
            "choices": [
                {"index": 0, "delta": delta or {}, "finish_reason": finish}
            ],
        }
        if usage is not None:
            payload["choices"] = []
            payload["usage"] = usage
        return payload

    async def generate() -> AsyncIterator[str]:
        next_index = 0
        saw_tool_call = False
        try:
            async for chunk in chunks:
                if chunk.kind == "text_delta":
                    yield frame(chunk_frame({"content": chunk.text}))
                elif chunk.kind == "tool_call":
                    saw_tool_call = True
                    raw = chunk.data if isinstance(chunk.data, list) else [chunk.data]
                    calls: list[dict[str, Any]] = []
                    for item in raw:
                        supplied = item.get("index") if isinstance(item, dict) else None
                        index = (
                            supplied
                            if isinstance(supplied, int) and not isinstance(supplied, bool)
                            else next_index
                        )
                        calls.append(_valid_tool_call(item, index))
                        next_index = index + 1
                    yield frame(chunk_frame({"tool_calls": calls}))
                elif chunk.kind == "usage":
                    yield frame(chunk_frame(usage=chunk.data))
                elif chunk.kind == "final":
                    yield frame(chunk_frame(finish="tool_calls" if saw_tool_call else "stop"))
                elif chunk.kind == "error":
                    yield frame({"error": {"message": _GENERIC_ERROR, "type": "server_error"}})
            yield "data: [DONE]\n\n"
        finally:
            await chunks.aclose()

    return generate()
