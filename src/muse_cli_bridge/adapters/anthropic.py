"""Anthropic Messages adapter.

Maps the engine-agnostic :class:`~muse_cli_bridge.models.Chunk` stream onto
Anthropic-shaped JSON frames. Every frame is one SSE ``data: {json}\\n\\n``
record. Each content block is opened with ``content_block_start`` before its
deltas and closed with ``content_block_stop``: text uses a text block (index 0
in the common case), while ``tool_call`` chunks produce a ``tool_use`` block
with ``input_json_delta`` fragments at a distinct index. The stream ends with
``message_delta`` (``stop_reason`` is ``tool_use`` when tool calls occurred,
otherwise ``end_turn``) followed by ``message_stop``.

No credential value ever reaches an error frame: engine error details are
replaced by a fixed, secret-free message.
"""

from __future__ import annotations

import json
import uuid
from collections.abc import AsyncIterator
from typing import Any

from ..models import ChatRequest, Chunk

_GENERIC_ERROR = "engine error"


def _message_id() -> str:
    return "msg_" + uuid.uuid4().hex[:24]


def _tool_fields(call: Any) -> tuple[str, str, str]:
    """Extract ``(id, name, partial_json)`` from an engine tool-call fragment.

    Both OpenAI-shaped (``function.arguments``) and Anthropic-shaped (``input``)
    fragments are accepted. Arguments already supplied as JSON text pass through
    unchanged; structured arguments are serialized to a JSON string.
    """
    item = call if isinstance(call, dict) else {}
    function = item.get("function") if isinstance(item.get("function"), dict) else {}
    call_id = item.get("id", "")
    name = function.get("name", item.get("name", ""))
    arguments = function.get("arguments", item.get("input", {}))
    partial_json = arguments if isinstance(arguments, str) else json.dumps(arguments, ensure_ascii=False)
    return str(call_id), str(name), partial_json


def build_anthropic_request(body: dict[str, Any]) -> ChatRequest:
    """Translate an Anthropic Messages request body into a ``ChatRequest``.

    Anthropic sends the system prompt as a top-level ``system`` field; the
    bridge uses a plain message list, so it becomes the first message.
    Unlike the OpenAI adapter, ``stream`` defaults to false here, matching the
    Anthropic Messages API default.
    """
    tools = body.get("tools")
    messages: list[dict[str, Any]] = []
    system = body.get("system")
    if isinstance(system, str) and system:
        messages.append({"role": "system", "content": system})
    elif isinstance(system, list):
        # Anthropic also allows a list of text/system blocks.
        for block in system:
            if isinstance(block, dict) and block.get("type") == "text" and block.get("text"):
                messages.append({"role": "system", "content": block["text"]})
    messages.extend(body.get("messages") or [])
    return ChatRequest(
        messages=messages,
        model=body.get("model"),
        stream=bool(body.get("stream", False)),
        tools=list(tools) if tools is not None else None,
        engine=body.get("engine"),
        workspace=body.get("workspace"),
    )


def to_anthropic_sse(chunks: AsyncIterator[Chunk], *, model: str) -> AsyncIterator[str]:
    """Yield Anthropic Messages SSE frames for *chunks*.

    The source iterator is always closed, including on early client disconnect,
    so the router can signal its engine to stop generating.
    """
    message_id = _message_id()

    def frame(payload: dict[str, Any]) -> str:
        data = json.dumps(payload, ensure_ascii=False, separators=(",", ":"))
        return f"data: {data}\n\n"

    def text_block_start(index: int) -> str:
        return frame({
            "type": "content_block_start",
            "index": index,
            "content_block": {"type": "text", "text": ""},
        })

    def tool_block_start(index: int, call_id: str, name: str) -> str:
        return frame({
            "type": "content_block_start",
            "index": index,
            "content_block": {"type": "tool_use", "id": call_id, "name": name, "input": {}},
        })

    def closing_frames(
        output_tokens: int, text_index: int | None, saw_tool_call: bool
    ) -> list[str]:
        frames: list[str] = []
        if text_index is not None:
            frames.append(frame({"type": "content_block_stop", "index": text_index}))
        frames.append(frame({
            "type": "message_delta",
            "delta": {
                "stop_reason": "tool_use" if saw_tool_call else "end_turn",
                "stop_sequence": None,
            },
            "usage": {"output_tokens": output_tokens},
        }))
        frames.append(frame({"type": "message_stop"}))
        return frames

    async def generate() -> AsyncIterator[str]:
        output_tokens = 0
        next_index = 0
        text_index: int | None = None
        saw_tool_call = False
        closed = False
        try:
            yield frame({
                "type": "message_start",
                "message": {
                    "id": message_id,
                    "type": "message",
                    "role": "assistant",
                    "model": model,
                    "content": [],
                    "stop_reason": None,
                    "stop_sequence": None,
                    "usage": {"input_tokens": 0, "output_tokens": 0},
                },
            })
            async for chunk in chunks:
                if chunk.kind == "text_delta":
                    if text_index is None:
                        text_index = next_index
                        next_index += 1
                        yield text_block_start(text_index)
                    yield frame({
                        "type": "content_block_delta",
                        "index": text_index,
                        "delta": {"type": "text_delta", "text": chunk.text},
                    })
                elif chunk.kind == "tool_call":
                    saw_tool_call = True
                    # A content block must be closed before the next one opens.
                    if text_index is not None:
                        yield frame({"type": "content_block_stop", "index": text_index})
                        text_index = None
                    raw = chunk.data if isinstance(chunk.data, list) else [chunk.data]
                    for call in raw:
                        call_id, name, partial_json = _tool_fields(call)
                        tool_index = next_index
                        next_index += 1
                        yield tool_block_start(tool_index, call_id, name)
                        yield frame({
                            "type": "content_block_delta",
                            "index": tool_index,
                            "delta": {
                                "type": "input_json_delta",
                                "partial_json": partial_json,
                            },
                        })
                        yield frame({"type": "content_block_stop", "index": tool_index})
                elif chunk.kind == "usage":
                    data = chunk.data if isinstance(chunk.data, dict) else {}
                    output_tokens = data.get("output_tokens", data.get("completion_tokens", 0))
                elif chunk.kind == "error":
                    yield frame({
                        "type": "error",
                        "error": {"type": "server_error", "message": _GENERIC_ERROR},
                    })
                elif chunk.kind == "final" and not closed:
                    for closing in closing_frames(output_tokens, text_index, saw_tool_call):
                        yield closing
                    closed = True
            # An engine may end without an explicit ``final`` chunk; still emit
            # the closing sequence exactly once so the SSE stream is complete.
            if not closed:
                for closing in closing_frames(output_tokens, text_index, saw_tool_call):
                    yield closing
        finally:
            await chunks.aclose()

    return generate()
