"""CDP engine: reuse this repository's ``muse2api`` bridge in-process.

Production traffic goes through an injectable async client with the small
contract ``async post(path, json) -> dict`` / ``async get(path) -> dict``.
By default the client wraps ``muse2api.app.create_app`` through
``httpx.ASGITransport`` when ``muse2api`` is importable, and otherwise talks to
an already-running bridge on ``127.0.0.1:<port>``. Tests inject a fake, so no
network, login or credential value ever takes part in the test path.

Only file *metadata* (presence / mode) from :func:`discover_credentials` is used
for health; credential contents are never read, logged or returned.
"""

from __future__ import annotations

import json
import logging
import os
from collections.abc import AsyncIterator
from typing import Any

from ..auth import discover_credentials
from ..models import ChatRequest, Chunk, Health

log = logging.getLogger(__name__)

_CHAT_PATH = "/v1/chat/completions"
_IMAGE_PATH = "/v1/images/generations"
_VIDEO_PATH = "/v1/videos"

# Fixed, secret-free strings. The detail names only the expected file name --
# never an absolute path, credential value or upstream exception text.
_NO_ACCOUNTS_DETAIL = (
    "no CDP accounts configured; run login in the muse-bridge dashboard "
    "and save accounts.json (mode 0600)"
)
_DISCOVERY_DETAIL = "credential discovery failed; unable to check CDP accounts.json"
_LOOSE_MODE_DETAIL = "accounts.json has loose permissions; chmod 0600 and retry"
_GENERIC_ERROR: dict[str, Any] = {"error": {"message": "upstream error", "type": "server_error"}}

_CAPABILITIES = frozenset({"chat", "image", "video", "multi_account"})


class _BridgeClient:
    """Adapter over ``httpx.AsyncClient`` exposing the injectable contract.

    When the in-process ASGI app is used, ``lifespan`` holds the already-entered
    FastAPI lifespan context; :meth:`aclose` exits it so loaded services can
    shut down cleanly.
    """

    def __init__(self, http: Any, lifespan: Any = None) -> None:
        self._http = http
        self._lifespan = lifespan

    async def post(self, path: str, json: dict[str, Any]) -> Any:  # noqa: A002 - client contract
        return await self._request("POST", path, json=json)

    async def get(self, path: str) -> Any:
        return await self._request("GET", path)

    async def _request(
        self, method: str, path: str, *, json: dict[str, Any] | None = None
    ) -> dict[str, Any]:
        response = await self._http.request(method, path, json=json)
        result: dict[str, Any] = {"status_code": response.status_code}
        if "application/json" in response.headers.get("content-type", ""):
            try:
                result.update(response.json())
            except ValueError:
                result["body"] = response.text
        else:
            # chat/completions answers with text/event-stream; keep the raw SSE
            # body so chat() can map it to Chunks.
            result["body"] = response.text
        return result

    async def aclose(self) -> None:
        try:
            await self._http.aclose()
        finally:
            lifespan, self._lifespan = self._lifespan, None
            if lifespan is not None:
                await lifespan.__aexit__(None, None, None)


async def _build_client() -> _BridgeClient:
    """In-process ASGI app when available; otherwise a local HTTP bridge.

    ``httpx.ASGITransport`` does not run FastAPI lifespan events, so the
    in-process path enters ``app.router.lifespan_context(app)`` explicitly;
    otherwise ``app.state.services`` would never be initialized and the bridge
    could not serve a request. The engine exits that context in ``close()``.
    """
    import httpx

    try:
        from muse2api.app import create_app
    except Exception:  # noqa: BLE001 - any import failure -> HTTP fallback
        log.debug("muse2api unavailable; using the local HTTP CDP bridge")
        port = (
            os.environ.get("MUSE_CLI_BRIDGE_CDP_PORT")
            or os.environ.get("MUSE2API_PORT")
            or "8765"
        )
        return _BridgeClient(httpx.AsyncClient(base_url=f"http://127.0.0.1:{port}"))

    app = create_app()
    lifespan = app.router.lifespan_context(app)
    await lifespan.__aenter__()
    try:
        # Reuse the bridge's own key for the in-process requests. The value is
        # sent as a header only -- never logged, never returned by health().
        api_key = getattr(app.state.services.settings, "api_key", "") or ""
        headers = {"Authorization": f"Bearer {api_key}"} if api_key else {}
        http = httpx.AsyncClient(
            transport=httpx.ASGITransport(app=app),
            base_url="http://muse2api",
            headers=headers,
        )
    except Exception as exc:
        await lifespan.__aexit__(type(exc), exc, exc.__traceback__)
        raise
    return _BridgeClient(http, lifespan=lifespan)


# --- response normalization ---------------------------------------------------


async def _as_text_chunks(value: Any) -> AsyncIterator[str]:
    """Yield raw text frames from any reasonable client response shape.

    Accepts a full SSE body (str/bytes), a mapping with ``body``/``text``/
    ``data``, a JSON mapping, a sequence, an async iterator of lines, or an
    object with ``aiter_lines()``/``text``. That keeps the engine usable with
    both the production adapter and minimal test fakes.
    """
    if value is None:
        return
    if isinstance(value, bytes):
        yield value.decode("utf-8", "replace")
        return
    if isinstance(value, str):
        yield value
        return
    if isinstance(value, dict):
        for key in ("body", "text", "content", "raw", "sse", "data"):
            if key in value:
                async for part in _as_text_chunks(value[key]):
                    yield part
                return
        yield json.dumps(value, ensure_ascii=False, default=str)
        return
    if isinstance(value, (list, tuple)):
        for item in value:
            async for part in _as_text_chunks(item):
                yield part
        return
    lines = getattr(value, "aiter_lines", None)
    if callable(lines):
        async for line in lines():
            yield line
        return
    if hasattr(value, "__aiter__"):
        async for item in value:
            async for part in _as_text_chunks(item):
                yield part
        return
    text = getattr(value, "text", None)
    if isinstance(text, str):
        yield text


def _data_payloads(text: str) -> list[str]:
    """Extract SSE ``data:`` payloads (and bare NDJSON lines) from a frame."""
    payloads: list[str] = []
    current: list[str] = []
    for line in text.splitlines():
        line = line.rstrip("\r")
        if line.startswith("data:"):
            current.append(line[5:].lstrip(" "))
            continue
        if current:
            payloads.append("\n".join(current))
            current = []
        if line.startswith(":") or line.startswith(("event:", "id:", "retry:")):
            continue
        if line.strip():
            payloads.append(line.strip())
    if current:
        payloads.append("\n".join(current))
    return payloads


def _chunks_from_event(event: Any) -> list[Chunk]:
    """Map one decoded OpenAI-style SSE event to zero or more Chunks."""
    chunks: list[Chunk] = []
    if not isinstance(event, dict):
        return chunks

    if "error" in event:
        # Never forward upstream error text: it may contain paths or secrets.
        chunks.append(Chunk(kind="error", data=dict(_GENERIC_ERROR)))
        return chunks

    usage = event.get("usage")
    if isinstance(usage, dict):
        chunks.append(Chunk(kind="usage", data=usage))

    choices = event.get("choices")
    if isinstance(choices, list):
        for choice in choices:
            if not isinstance(choice, dict):
                continue
            for container in (choice.get("delta"), choice.get("message")):
                if not isinstance(container, dict):
                    continue
                content = container.get("content")
                if isinstance(content, str) and content:
                    chunks.append(Chunk(kind="text_delta", text=content))
                tool_calls = container.get("tool_calls")
                if isinstance(tool_calls, list) and tool_calls:
                    chunks.append(Chunk(kind="tool_call", data=tool_calls))
            if choice.get("finish_reason") is not None:
                chunks.append(Chunk(kind="final"))

    if not chunks:
        text = event.get("text")
        if isinstance(text, str) and text:
            chunks.append(Chunk(kind="text_delta", text=text))
    return chunks


class CdpEngine:
    """Stream chat and generate media through the existing CDP bridge."""

    name = "cdp"

    def __init__(self, client: Any | None = None) -> None:
        self._client = client
        self._owns_client = client is None

    def capabilities(self) -> frozenset[str]:
        return frozenset(_CAPABILITIES)

    async def health(self) -> Health:
        """Report ``degraded`` with a login instruction until accounts exist."""
        try:
            credentials = discover_credentials()
            credential = credentials.get("cdp")
        except Exception:  # noqa: BLE001 - degraded, never leak exception text
            return Health(status="degraded", detail=_DISCOVERY_DETAIL)
        if credential is None or not credential.present:
            return Health(status="degraded", detail=_NO_ACCOUNTS_DETAIL)
        if not credential.mode_ok:
            return Health(status="degraded", detail=_LOOSE_MODE_DETAIL)
        return Health(status="ok")

    async def _get_client(self) -> Any:
        if self._client is None:
            self._client = await _build_client()
        return self._client

    async def chat(self, req: ChatRequest) -> AsyncIterator[Chunk]:
        """POST ``/v1/chat/completions`` and map its SSE stream to Chunks."""
        body: dict[str, Any] = {"messages": req.messages, "stream": req.stream}
        if req.model:
            body["model"] = req.model
        if req.tools:
            body["tools"] = req.tools

        try:
            client = await self._get_client()
            response = await client.post(_CHAT_PATH, json=body)
        except Exception:  # noqa: BLE001 - an upstream failure is a chunk, not a crash
            yield Chunk(kind="error", data=dict(_GENERIC_ERROR))
            return

        saw_final = False
        saw_error = False
        async for frame in _as_text_chunks(response):
            for payload in _data_payloads(frame):
                if payload == "[DONE]":
                    continue
                try:
                    event = json.loads(payload)
                except (TypeError, ValueError):
                    continue
                for chunk in _chunks_from_event(event):
                    if chunk.kind == "final":
                        saw_final = True
                    elif chunk.kind == "error":
                        saw_error = True
                    yield chunk
        if not saw_final and not saw_error:
            yield Chunk(kind="final")

    async def generate_image(self, prompt: str) -> dict:
        """Generate an image; the prompt is forwarded verbatim."""
        client = await self._get_client()
        return await client.post(_IMAGE_PATH, json={"prompt": prompt})

    async def generate_video(self, prompt: str) -> dict:
        """Generate a video; the prompt is forwarded verbatim."""
        client = await self._get_client()
        return await client.post(_VIDEO_PATH, json={"prompt": prompt})

    async def close(self) -> None:
        """Close only a client this engine created; injected clients stay open."""
        if not self._owns_client or self._client is None:
            return
        client = self._client
        self._client = None
        closer = getattr(client, "aclose", None)
        if callable(closer):
            try:
                await closer()
            except Exception:  # noqa: BLE001
                log.debug("failed to close the CDP client")


__all__ = ["CdpEngine"]
