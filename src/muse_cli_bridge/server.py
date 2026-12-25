"""FastAPI HTTP surface for the bridge (OpenAI-compatible endpoints).

The router is consumed strictly through its ``stream(req)`` async generator.
On client disconnect the streaming response closes that generator in a
``finally`` block, which in turn lets the router signal its active engine to
stop generating. No bind address is configured here — ``serve --http`` (Task
10) supplies it via :data:`DEFAULT_BIND`.
"""

from __future__ import annotations

import hmac
import json
import os
import time
import uuid
from collections.abc import AsyncIterator, Callable, Iterable
from typing import Any, Protocol

from fastapi import FastAPI, Request
from fastapi.responses import JSONResponse, Response, StreamingResponse
from starlette.types import ASGIApp, Receive, Scope, Send

from .adapters.anthropic import build_anthropic_request, to_anthropic_sse
from .adapters.openai import build_chat_request, to_openai_sse
from .errors import BridgeError
from .models import ChatRequest, Chunk

DEFAULT_MODEL = "muse"
# Single source of truth for ``serve --http``'s loopback-only default bind.
DEFAULT_BIND = "127.0.0.1:8765"
_ADMIN_KEY_ENV = "MUSE2API_ADMIN_KEY"
_FIXED_AUTH_MESSAGE = "authentication required"
_MODELS = (DEFAULT_MODEL,)


class Router(Protocol):
    """Structural type for the router supplied by Task 9."""

    async def stream(self, req: ChatRequest) -> AsyncIterator[Chunk]: ...


def _completion_id() -> str:
    return "chatcmpl-" + uuid.uuid4().hex[:24]


def _message_id() -> str:
    return "msg_" + uuid.uuid4().hex[:24]


def _error_frame(message: str) -> str:
    payload = {"error": {"message": message, "type": "server_error"}}
    return "data: " + json.dumps(payload, separators=(",", ":")) + "\n\n"


def _safe_message(exc: BridgeError) -> str:
    """Fixed, secret-free message keyed by status; never echo ``str(exc)``.

    Upstream error text can carry credential values, so only a small set of
    pre-approved messages keyed by HTTP status is exposed to clients.
    """
    if exc.status_code == 503:
        return "engine unavailable: authentication required"
    if exc.status_code == 502:
        return "all engines failed"
    return "internal error"


def _token_matches(token: str, admin_key: str) -> bool:
    """Constant-time compare of UTF-8 bytes; never logs or echoes either value."""
    if not token:
        return False
    return hmac.compare_digest(token.encode("utf-8"), admin_key.encode("utf-8"))


def _header_values(headers: Iterable[tuple[bytes, bytes]], name: bytes) -> list[str]:
    """Collect raw ASGI header values for *name* (ASGI keys are lowercase bytes)."""
    return [value.decode("latin-1", "replace") for key, value in headers if key.lower() == name]


def _asgi_authorized(headers: Iterable[tuple[bytes, bytes]], admin_key: str) -> bool:
    """Accept Bearer and x-api-key independently: one bad header cannot veto the other."""
    for value in _header_values(headers, b"authorization"):
        parts = value.split(None, 1)
        if (
            len(parts) == 2
            and parts[0].lower() == "bearer"
            and _token_matches(parts[1].strip(), admin_key)
        ):
            return True
    for value in _header_values(headers, b"x-api-key"):
        if _token_matches(value.strip(), admin_key):
            return True
    return False


def _unauthorized(path: str) -> JSONResponse:
    """Fixed, secret-free 401 body in the shape the calling client expects."""
    if path == "/v1/messages":
        content: dict[str, Any] = {
            "type": "error",
            "error": {"type": "authentication_error", "message": _FIXED_AUTH_MESSAGE},
        }
    else:
        content = {"error": {"message": _FIXED_AUTH_MESSAGE, "type": "invalid_request_error"}}
    return JSONResponse(status_code=401, content=content)


class AdminKeyMiddleware:
    """Pure ASGI auth guard: no BaseHTTPMiddleware, no extra task boundary.

    Keeping the downstream app in the same task preserves the SSE disconnect
    invariant: closing the response body iterator still reaches ``aclose()`` on
    the router's generator and therefore the active engine.
    """

    def __init__(self, app: ASGIApp, admin_key: str) -> None:
        self.app = app
        self.admin_key = admin_key

    async def __call__(self, scope: Scope, receive: Receive, send: Send) -> None:
        if scope["type"] != "http" or _asgi_authorized(
            scope.get("headers", ()), self.admin_key
        ):
            await self.app(scope, receive, send)
            return
        await _unauthorized(scope.get("path", ""))(scope, receive, send)


def _anthropic_usage(usage: dict[str, Any] | None) -> dict[str, int]:
    """Map an engine usage chunk onto Anthropic's token fields."""
    data = usage if isinstance(usage, dict) else {}
    return {
        "input_tokens": data.get("input_tokens", data.get("prompt_tokens", 0)),
        "output_tokens": data.get("output_tokens", data.get("completion_tokens", 0)),
    }


def streaming_response(
    chunks: AsyncIterator[Chunk],
    *,
    model: str,
    to_sse: Callable[..., AsyncIterator[str]] = to_openai_sse,
) -> StreamingResponse:
    """Build the SSE response for *chunks*, closing them on any early exit."""

    async def events() -> AsyncIterator[str]:
        try:
            async for frame in to_sse(chunks, model=model):
                yield frame
        except BridgeError as exc:
            yield _error_frame(_safe_message(exc))
        except Exception:  # noqa: BLE001 - never leak upstream details
            yield _error_frame("internal error")
        finally:
            # Closing the router's generator propagates cancellation to the
            # active engine (the engine's async generator is closed).
            await chunks.aclose()

    return StreamingResponse(
        events(),
        media_type="text/event-stream",
        headers={"Cache-Control": "no-cache", "X-Accel-Buffering": "no"},
    )


def create_app(router: Router) -> FastAPI:
    """Build the FastAPI application around *router*."""
    app = FastAPI(title="muse-cli-bridge", version="0.1.0")
    app.state.router = router

    # Captured once, at app creation: an unset/empty key keeps the bridge fully
    # open for offline use. A set key guards *every* route, including future ones.
    admin_key = os.environ.get(_ADMIN_KEY_ENV) or ""

    if admin_key:
        app.add_middleware(AdminKeyMiddleware, admin_key=admin_key)

    @app.get("/v1/models")
    async def models() -> dict[str, Any]:
        created = int(time.time())
        return {
            "object": "list",
            "data": [
                {"id": name, "object": "model", "created": created, "owned_by": "muse-cli-bridge"}
                for name in _MODELS
            ],
        }

    @app.post("/v1/chat/completions")
    async def chat_completions(request: Request) -> Response:
        try:
            body = await request.json()
        except (ValueError, UnicodeDecodeError):
            return JSONResponse(
                status_code=400,
                content={"error": {"message": "invalid JSON body", "type": "invalid_request_error"}},
            )
        if not isinstance(body, dict):
            return JSONResponse(
                status_code=400,
                content={"error": {"message": "body must be an object", "type": "invalid_request_error"}},
            )

        req = build_chat_request(body)
        model = req.model or DEFAULT_MODEL

        try:
            chunks = router.stream(req)
        except BridgeError as exc:
            return JSONResponse(
                status_code=exc.status_code,
                content={"error": {"message": _safe_message(exc), "type": "server_error"}},
            )

        if req.stream:
            return streaming_response(chunks, model=model)

        # Non-streaming: aggregate deltas into one completion object.
        parts: list[str] = []
        final_text = ""
        finish = "stop"
        usage: dict[str, Any] | None = None
        tool_calls: list[Any] = []
        error: BridgeError | None = None
        try:
            async for chunk in chunks:
                if chunk.kind == "text_delta":
                    parts.append(chunk.text)
                elif chunk.kind == "final":
                    final_text = chunk.text
                    finish = "stop"
                elif chunk.kind == "usage":
                    usage = chunk.data
                elif chunk.kind == "tool_call":
                    calls = chunk.data if isinstance(chunk.data, list) else [chunk.data]
                    tool_calls.extend(calls)
                elif chunk.kind == "error":
                    error = BridgeError("engine error")
        except BridgeError as exc:
            error = exc
        except Exception:  # noqa: BLE001 - never leak upstream details
            error = BridgeError("internal error")
        finally:
            await chunks.aclose()

        if error is not None:
            return JSONResponse(
                status_code=error.status_code,
                content={"error": {"message": _safe_message(error), "type": "server_error"}},
            )

        message: dict[str, Any] = {
            "role": "assistant",
            "content": "".join(parts) or final_text,
        }
        if tool_calls:
            message["tool_calls"] = tool_calls
            finish = "tool_calls"

        payload: dict[str, Any] = {
            "id": _completion_id(),
            "object": "chat.completion",
            "created": int(time.time()),
            "model": model,
            "choices": [{"index": 0, "message": message, "finish_reason": finish}],
        }
        if usage is not None:
            payload["usage"] = usage
        return JSONResponse(content=payload)

    @app.post("/v1/messages")
    async def messages(request: Request) -> Response:
        try:
            body = await request.json()
        except (ValueError, UnicodeDecodeError):
            return JSONResponse(
                status_code=400,
                content={"type": "error", "error": {"type": "invalid_request_error", "message": "invalid JSON body"}},
            )
        if not isinstance(body, dict):
            return JSONResponse(
                status_code=400,
                content={"type": "error", "error": {"type": "invalid_request_error", "message": "body must be an object"}},
            )

        req = build_anthropic_request(body)
        model = req.model or DEFAULT_MODEL

        try:
            chunks = router.stream(req)
        except BridgeError as exc:
            return JSONResponse(
                status_code=exc.status_code,
                content={"type": "error", "error": {"type": "server_error", "message": _safe_message(exc)}},
            )

        if req.stream:
            return streaming_response(chunks, model=model, to_sse=to_anthropic_sse)

        # Non-streaming: aggregate chunks into one Anthropic Messages object.
        parts: list[str] = []
        final_text = ""
        usage: dict[str, Any] | None = None
        content_blocks: list[dict[str, Any]] = []
        error: BridgeError | None = None
        try:
            async for chunk in chunks:
                if chunk.kind == "text_delta":
                    parts.append(chunk.text)
                elif chunk.kind == "final":
                    final_text = chunk.text
                elif chunk.kind == "usage":
                    usage = chunk.data if isinstance(chunk.data, dict) else None
                elif chunk.kind == "tool_call":
                    raw = chunk.data if isinstance(chunk.data, list) else [chunk.data]
                    for call in raw:
                        if not isinstance(call, dict):
                            continue
                        function = call.get("function") if isinstance(call.get("function"), dict) else {}
                        content_blocks.append({
                            "type": "tool_use",
                            "id": call.get("id", ""),
                            "name": function.get("name", call.get("name", "")),
                            "input": function.get("arguments", call.get("input", {})),
                        })
                elif chunk.kind == "error":
                    error = BridgeError("engine error")
        except BridgeError as exc:
            error = exc
        except Exception:  # noqa: BLE001 - never leak upstream details
            error = BridgeError("internal error")
        finally:
            await chunks.aclose()

        if error is not None:
            return JSONResponse(
                status_code=error.status_code,
                content={"type": "error", "error": {"type": "server_error", "message": _safe_message(error)}},
            )

        text = "".join(parts) or final_text
        content: list[dict[str, Any]] = []
        if text:
            content.append({"type": "text", "text": text})
        content.extend(content_blocks)
        payload: dict[str, Any] = {
            "id": _message_id(),
            "type": "message",
            "role": "assistant",
            "model": model,
            "content": content,
            "stop_reason": "tool_use" if content_blocks else "end_turn",
            "stop_sequence": None,
            "usage": _anthropic_usage(usage),
        }
        return JSONResponse(content=payload)

    return app
