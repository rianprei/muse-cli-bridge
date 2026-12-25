"""Noise personal-agent engine: the private muse.ai gateway client.

The wire protocol is the one used by the muse.ai web app and documented in
``nikships/muse-cli`` (MIT): HTTPS auth with a Chrome TLS fingerprint,
``Noise_XX_25519_AESGCM_SHA256`` over a WebSocket, and protobuf envelopes.
The two descriptor blobs and the route table under ``assets/`` are vendored
from that project; see ``assets/NOTICE``.

All network work lives in :class:`NoiseTransport`.  Callers (and tests) talk
to the small injectable ``transport`` interface::

    await transport.connect(ws_url, headers) -> Session
    await transport.send({"route": ..., "body": ...}) -> dict
    await transport.close()

No cookie, token or secret value is ever logged, returned in an error, or
placed in a ``Health.detail`` string.
"""

from __future__ import annotations

import asyncio
import json
import logging
import os
import stat
import struct
import time
import urllib.parse
import uuid
from collections.abc import AsyncIterator
from contextlib import suppress
from functools import lru_cache
from pathlib import Path
from typing import Any

from ..auth import discover_credentials
from ..models import ChatRequest, Chunk, Health

log = logging.getLogger(__name__)

# --- vendored protocol assets -------------------------------------------------
_ASSETS = Path(__file__).resolve().parent / "assets"
GATEWAY_WS_URL = "wss://hatch.metaaivm.com/v1/noise"
WAKE_ENDPOINT = "https://muse.ai/api/hatch/vm/wake"
UA = (
    "Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7) AppleWebKit/537.36 "
    "(KHTML, like Gecko) Chrome/153.0.0.0 Safari/537.36"
)
DEFAULT_TIMEOUT = 30
# Every blocking websocket write/read carries a deadline. The Noise handshake
# already used 20s; share the constant so a stalled streamed frame cannot hang
# the caller forever.
_IO_TIMEOUT = 20.0
# ``chat.send`` can answer directly or only show up in ``chat.history``. Name
# the polling deadline instead of hiding a magic multiplier in the loop.
_CHAT_POLL_TIMEOUT = DEFAULT_TIMEOUT * 10
# Live preview: history publishes a partial assistant event whose display_text
# grows until status becomes "completed". Poll fast enough to look streamed.
_CHAT_STREAM_INTERVAL = 0.4
_CHAT_STREAM_IDLE = 6.0
# The gateway's activity feed records web searches, file edits and tool phases
# with an ISO timestamp; only rows newer than the send are surfaced.
_ACTIVITY_ROUTE = "activity.list"

# Auto-wake budget. The pro TUI waits at most 90s for ``connect``/``send``; the
# worst case is (attempts * websocket timeout) + (retries * wake POST timeout)
# + the backoff delays. With 4 attempts, 3 wakes and 6s of delay that is 70s.
# Keep these constants explicit so a regression is caught by an offline test.
_WAKE_DELAYS = (1.0, 2.0, 3.0)
_WS_CONNECT_TIMEOUT = 10.0
_WAKE_POST_TIMEOUT = 8.0
_MAX_CONNECT_ATTEMPTS = len(_WAKE_DELAYS) + 1
# ``_authenticate`` may wake once *before* the websocket retry loop, so the
# transport enforces one shared budget instead of trusting each call site.
_MAX_WAKE_ATTEMPTS = _MAX_CONNECT_ATTEMPTS
AUTH_TIMEOUT = 20.0
SESSION_ENDPOINT = "https://muse.ai/api/session"
AUTH_CHECK_ENDPOINT = "https://muse.ai/api/auth/check"
HATCH_TOKEN_ENDPOINT = "https://muse.ai/api/hatch/token"
# A cached VM id from the last successful connect. 0600, never a token.
VM_STATE_PATH = Path.home() / ".config" / "muse-cli-bridge" / "vm_id"

# Logical routes exposed by the engine -> real gateway method names.
ROUTE_CHAT_SEND = "chat.send"
ROUTE_CHAT_HISTORY = "chat.history"
ROUTE_GOALS_LIST = "goals.list"
ROUTE_IDEAS_LIST = "ideas.list"
ROUTE_FEED_LIST = "feed.list"
ROUTE_SESSIONS_LIST = "sessions.list"

_ROUTE_MAP: dict[str, str] = {
    ROUTE_CHAT_SEND: "chat.stream",
    ROUTE_CHAT_HISTORY: "chat.history",
    ROUTE_GOALS_LIST: "goals.list",
    ROUTE_IDEAS_LIST: "api.idea-cards.list",
    ROUTE_FEED_LIST: "feed.list",
    ROUTE_SESSIONS_LIST: "sessions.list",
}
_SERVICE_IDS = {
    "daemon": 0,
    "sentinel": 1,
    "vault": 2,
    "authd": 3,
    "ssh_access": 4,
    "yolk": 5,
}


class NoiseAuthError(RuntimeError):
    """Authentication setup failed. Messages never contain cookie values."""


class GatewayError(RuntimeError):
    """A gateway call failed. Only a bounded HTTP status is reported."""

    def __init__(self, status: int) -> None:
        # Interpolate an integer only. A caller must not be able to smuggle a
        # cookie or bearer token into the message through this argument.
        safe = (
            status
            if isinstance(status, int) and not isinstance(status, bool) and 0 <= status <= 599
            else -1
        )
        super().__init__(f"gateway status={safe}")
        self.status = safe


class VmAsleepError(RuntimeError):
    """The personal VM rejected a websocket upgrade while suspended.

    Raised by :meth:`NoiseTransport._open_websocket` from a typed curl_cffi
    error. Its message is fixed and content-free: no token, cookie or URL is
    ever placed in it.
    """


# --- lazy protocol helpers ----------------------------------------------------


@lru_cache(maxsize=1)
def load_protobuf() -> tuple[Any, dict[str, Any]]:
    """Build the protobuf message classes from the vendored descriptors."""
    from google.protobuf import descriptor_pb2, descriptor_pool, message_factory

    pool = descriptor_pool.DescriptorPool()
    for index in (0, 1):
        descriptor = descriptor_pb2.FileDescriptorProto()
        descriptor.ParseFromString((_ASSETS / f"desc{index}.bin").read_bytes())
        pool.Add(descriptor)
    names = (
        "NoiseTransportFrame",
        "ServiceRequest",
        "ServiceResponse",
        "ServiceFrame",
        "ApplicationRequest",
        "ApplicationResponse",
        "BodyChunk",
        "Header",
        "Reset",
    )
    classes = {
        name: message_factory.GetMessageClass(
            pool.FindMessageTypeByName(
                "ingress_rev_proxy.NoiseTransportFrame"
                if name == "NoiseTransportFrame"
                else f"hatch.noise.{name}"
            )
        )
        for name in names
    }
    return pool, classes


@lru_cache(maxsize=1)
def _routes() -> dict[str, dict[str, Any]]:
    """Load the vendored route table (method name -> route metadata)."""
    entries: list[dict[str, Any]] = json.loads((_ASSETS / "routes.json").read_text(encoding="utf-8"))
    return {entry["method"]: entry for entry in entries}


def frame_payload(
    chunk_id: int, chunk_index: int, total_chunks: int, payload: bytes
) -> bytes:
    """Serialize one Noise transport frame."""
    _, classes = load_protobuf()
    frame = classes["NoiseTransportFrame"](
        chunk_id=chunk_id,
        chunk_index=chunk_index,
        total_chunks=total_chunks,
        payload=bytes(payload),
    )
    return frame.SerializeToString()


def reassemble_chunk(
    chunks: dict[int, dict[int, bytes]],
    chunk_id: int,
    chunk_index: int,
    total_chunks: int,
    payload: bytes,
) -> bytes | None:
    """Buffer a frame part; return the joined payload once complete.

    Replies over one Noise message (65535 bytes) are split into frames that
    share ``chunk_id``. Frames with other ids can interleave, hence the
    per-id buffer. Returns ``None`` while parts are still missing.
    """
    if total_chunks <= 1:
        return bytes(payload)
    parts = chunks.setdefault(chunk_id, {})
    parts[chunk_index] = bytes(payload)
    if all(i in parts for i in range(total_chunks)):
        joined = b"".join(parts[i] for i in range(total_chunks))
        del chunks[chunk_id]
        return joined
    return None


def _new_initiator(private: bytes) -> Any:
    from noise.connection import Keypair, NoiseConnection

    noise = NoiseConnection.from_name(b"Noise_XX_25519_AESGCM_SHA256")
    noise.set_as_initiator()
    noise.set_keypair_from_private_bytes(Keypair.STATIC, bytes(private))
    noise.start_handshake()
    return noise


def _new_responder(private: bytes) -> Any:
    from noise.connection import Keypair, NoiseConnection

    noise = NoiseConnection.from_name(b"Noise_XX_25519_AESGCM_SHA256")
    noise.set_as_responder()
    noise.set_keypair_from_private_bytes(Keypair.STATIC, bytes(private))
    noise.start_handshake()
    return noise


def _handshake_in_memory(initiator: Any, responder: Any) -> None:
    """Run the three Noise XX messages locally (test / self-check helper)."""
    responder.read_message(initiator.write_message(b""))
    initiator.read_message(responder.write_message(b""))
    responder.read_message(initiator.write_message(b""))


# --- cookies -----------------------------------------------------------------


def load_cookies(path: Path) -> str:
    """Return a ``Cookie`` header value from a jar; require ``hatch_sess``.

    Only the cookie required for auth is returned; errors never quote values.
    """
    path = Path(path)
    try:
        text = path.read_text(encoding="utf-8", errors="replace")
    except OSError:
        raise NoiseAuthError("cookie file could not be read") from None
    raw = text.strip()
    if raw.startswith("{"):
        try:
            parsed = json.loads(raw)
        except json.JSONDecodeError:
            parsed = None
        if isinstance(parsed, dict):
            values = parsed.get("cookies") if isinstance(parsed.get("cookies"), dict) else parsed
            if isinstance(values, dict) and values.get("hatch_sess"):
                return "; ".join(f"{key}={value}" for key, value in values.items())

    # Netscape jar format. Checked before the 'k=v' heuristic so a value that
    # itself contains '=' cannot be mistaken for a whole jar.
    parts: list[str] = []
    jar_rows = False
    for line in text.splitlines():
        line = line.removeprefix("#HttpOnly_")
        if not line.strip() or line.lstrip().startswith("#"):
            continue
        columns = line.split("\t")
        if len(columns) >= 7:
            jar_rows = True
            if columns[0].lower() in ("muse.ai", ".muse.ai"):
                parts.append(f"{columns[5]}={columns[6]}")
    if any(part.split("=", 1)[0] == "hatch_sess" for part in parts):
        return "; ".join(parts)

    if not jar_rows and "hatch_sess=" in raw:
        for line in raw.splitlines():
            line = line.strip()
            if line and not line.startswith("#") and "=" in line and "hatch_sess=" in line:
                return " ".join(raw.split())

    raise NoiseAuthError("cookie file has no usable hatch_sess cookie")


def _cookie_keys(path: Path) -> frozenset[str]:
    """Return only cookie *names* from a jar (never values).

    Used by ``health()`` so it can verify that ``hatch_sess`` is present
    without any value reaching ``Health.detail``, a log or an error message.
    """
    try:
        text = Path(path).read_text(encoding="utf-8", errors="replace")
    except OSError:
        return frozenset()
    keys: set[str] = set()
    if text.strip().startswith("{"):
        try:
            parsed = json.loads(text)
        except json.JSONDecodeError:
            parsed = None
        if isinstance(parsed, dict):
            values = parsed.get("cookies") if isinstance(parsed.get("cookies"), dict) else parsed
            if isinstance(values, dict):
                keys.update(str(key) for key in values)
    for line in text.splitlines():
        line = line.removeprefix("#HttpOnly_")
        if not line.strip() or line.lstrip().startswith("#"):
            continue
        columns = line.split("\t")
        if len(columns) >= 7:
            if columns[0].lower() in ("muse.ai", ".muse.ai"):
                keys.add(columns[5])
        elif "=" in line:
            keys.add(line.split("=", 1)[0].strip())
    return frozenset(keys)


# --- reply mapping ------------------------------------------------------------


def _safe_seq(value: Any, default: int = 0) -> int:
    """Coerce a gateway ``seq`` to a non-negative int without ever raising.

    Real history events carry an int, but a partial/replayed wire message can
    carry a numeric string, a float or ``null``. Calling ``int()`` on those
    would strand the whole chat on one malformed event. ``bool`` is excluded
    even though it subclasses ``int`` in Python.
    """
    if isinstance(value, bool) or value is None:
        return default
    if isinstance(value, int):
        return value if value >= 0 else default
    if isinstance(value, float):
        return int(value) if value.is_integer() and value >= 0 else default
    if isinstance(value, str):
        text = value.strip()
        if text.isdigit():
            return int(text)
    return default


def _reply_text(result: dict[str, Any]) -> str:
    """Extract assistant text from a transport reply (no secrets involved)."""
    if not isinstance(result, dict):
        return ""
    body = result.get("body")
    if isinstance(body, str):
        return body
    if isinstance(body, dict):
        for key in ("text", "reply", "response", "display_text", "final", "content"):
            value = body.get(key)
            if isinstance(value, str) and value:
                return value
        events = body.get("chat_events")
        if isinstance(events, list):
            for event in reversed(events):
                if not isinstance(event, dict):
                    continue
                payload = event.get("payload") if isinstance(event.get("payload"), dict) else {}
                legacy = event.get("event_name") == "message.assistant"
                compact = event.get("role") == "assistant" and bool(event.get("text"))
                if not (legacy or compact):
                    continue
                for candidate in (
                    event.get("display_text"),
                    event.get("text"),
                    payload.get("display_text"),
                    payload.get("text"),
                    payload.get("content"),
                ):
                    if isinstance(candidate, str) and candidate:
                        return candidate
    value = result.get("text")
    return value if isinstance(value, str) else ""


def _assistant_event_view(event: Any, baseline: int = 0) -> tuple[str, bool, int] | None:
    """Return ``(text, completed, seq)`` for a current assistant event.

    The gateway writes an event as soon as the model starts replying: its
    ``display_text`` grows over several polls while ``payload.status`` is
    absent, then flips to ``completed``. That partial text is the real preview
    the TUI needs; ``_assistant_event_reply`` only sees the finished form.
    """
    if not isinstance(event, dict):
        return None
    if event.get("reply_to_message_id"):
        return None
    payload = event.get("payload") if isinstance(event.get("payload"), dict) else {}
    if payload.get("reply_to_message_id"):
        return None
    seq = _safe_seq(event.get("seq"))
    if seq <= baseline:
        return None
    if not (
        event.get("event_name") == "message.assistant" or event.get("role") == "assistant"
    ):
        return None
    text = ""
    for source in (event, payload):
        candidate = source.get("display_text") or source.get("text")
        if isinstance(candidate, str) and candidate:
            text = candidate
            break
    if not text:
        return None
    status = payload.get("status") or event.get("status")
    completed = status == "completed" or (
        event.get("event_name") != "message.assistant" and bool(status)
    )
    return text, completed, seq


# Fields mirrored by trace mode. Deliberately narrow: no tokens, cookies,
# websocket URLs or arbitrary payloads can reach the TUI through this path.
_TRACE_EVENT_KEYS = ("event", "type", "seq", "ts_ms", "event_name", "role")
_TRACE_PAYLOAD_KEYS = (
    "activity_text", "activity_code", "status", "title", "status_title",
    "subtitle", "display_text", "text", "query", "tool", "name", "kind",
    "message_id", "session_id", "agent_id", "change", "state", "phase",
    "locked", "pending_approval_count", "active_subagent_count",
)


def _trace_record(record: dict[str, Any]) -> dict[str, Any]:
    """Project one gateway event into a short, secret-free trace row."""
    payload = record.get("payload") if isinstance(record.get("payload"), dict) else {}
    row: dict[str, Any] = {}
    for key in _TRACE_EVENT_KEYS:
        value = record.get(key)
        if isinstance(value, (str, int, float)) and not isinstance(value, bool):
            row[key] = str(value)[:120] if isinstance(value, str) else value
    for key in _TRACE_PAYLOAD_KEYS:
        value = payload.get(key)
        if isinstance(value, (str, int, float)) and not isinstance(value, bool):
            row[key] = str(value)[:300] if isinstance(value, str) else value
    # The activity feed carries query/tool names one level deeper.
    details = payload.get("details") if isinstance(payload.get("details"), dict) else {}
    items = details.get("items") if isinstance(details.get("items"), list) else []
    tools = []
    for item in items[:4]:
        if isinstance(item, dict):
            tools.append(
                {
                    key: str(item.get(key, ""))[:200]
                    for key in ("query", "tool", "title", "name")
                    if isinstance(item.get(key), str)
                }
            )
    if tools:
        row["items"] = tools
    return row


def _activity_rows(raw: bytes, since_ms: int) -> list[dict[str, str]]:
    """Extract new activity feed rows (web searches, file edits, tool phases).

    ``activity.list`` returns ``{"days":[{"activities":[...]}]}``. Only rows
    timestamped after the send are returned, so an old search never replays as
    if the model were running it now. Every value is a short, plain string.
    """
    parsed = NoiseTransport._json_body(raw)
    result = parsed.get("result", parsed) if isinstance(parsed, dict) else parsed
    days = result.get("days") if isinstance(result, dict) else None
    if not isinstance(days, list):
        return []
    rows: list[dict[str, str]] = []
    for day in days:
        if not isinstance(day, dict):
            continue
        for item in day.get("activities", []):
            if not isinstance(item, dict):
                continue
            ts = str(item.get("timestamp") or "")
            try:
                from datetime import datetime

                when = datetime.fromisoformat(ts.replace("Z", "+00:00"))
                at_ms = int(when.timestamp() * 1000)
            except (ValueError, TypeError, OverflowError):
                at_ms = 0
            if at_ms and at_ms < since_ms - 1000:
                continue
            rows.append(
                {
                    "type": str(item.get("type") or "")[:40],
                    "title": str(item.get("title") or "")[:300],
                    "status_title": str(item.get("status_title") or "")[:200],
                    "status": str(item.get("status") or "")[:40],
                    "at_ms": str(at_ms),
                }
            )
    return rows[:6]


def _assistant_event_reply(event: Any, baseline: int = 0) -> tuple[str, int] | None:
    """Return ``(text, seq)`` when a history event is a finished assistant reply.

    Both gateway generations are accepted: the legacy
    ``event_name == "message.assistant"`` with ``payload.status``, and the
    compact ``{"role": "assistant", "text": ...}`` shape. Follow-ups are
    rejected by their ``reply_to_message_id`` marker and anything at or below
    ``baseline`` is an old reply, not the answer to the current message.
    """
    if not isinstance(event, dict):
        return None
    if event.get("reply_to_message_id"):
        return None
    payload = event.get("payload") if isinstance(event.get("payload"), dict) else {}
    if payload.get("reply_to_message_id"):
        return None
    seq = _safe_seq(event.get("seq"))
    if seq <= baseline:
        return None
    legacy = event.get("event_name") == "message.assistant" and bool(payload.get("status"))
    compact = event.get("role") == "assistant" and bool(event.get("text"))
    if not (legacy or compact):
        return None
    text = _reply_text({"body": event})
    return (text, seq) if text else None


def _extract_list(result: dict[str, Any], *keys: str) -> list[dict]:
    """Pull a list of records out of a transport reply."""
    if not isinstance(result, dict):
        return []
    body = result.get("body")
    if isinstance(body, list):
        return [item for item in body if isinstance(item, dict)]
    if not isinstance(body, dict):
        return []
    for key in keys:
        value = body.get(key)
        if isinstance(value, list):
            return [item for item in value if isinstance(item, dict)]
    nested = body.get("result")
    if isinstance(nested, dict):
        return _extract_list({"body": nested}, *keys)
    return []


def _prompt_from(req: ChatRequest) -> str:
    """Use the most recent user message as the prompt (text parts only)."""
    for message in reversed(req.messages):
        if not isinstance(message, dict) or message.get("role") != "user":
            continue
        content = message.get("content", "")
        if isinstance(content, str):
            return content
        if isinstance(content, list):
            parts: list[str] = []
            for part in content:
                if isinstance(part, str):
                    parts.append(part)
                elif isinstance(part, dict) and isinstance(part.get("text"), str):
                    parts.append(part["text"])
            return "\n".join(parts)
    return ""


# --- engine ------------------------------------------------------------------


class NoiseEngine:
    """Engine backed by the user's personal muse.ai agent over Noise XX."""

    name = "noise"

    def __init__(
        self,
        cookie_path: Path | None = None,
        *,
        transport: Any | None = None,
    ) -> None:
        self.cookie_path = (
            Path(cookie_path)
            if cookie_path is not None
            else discover_credentials()["noise"].path
        )
        self._transport = transport if transport is not None else NoiseTransport()
        self._connected = False
        self._connect_lock = asyncio.Lock()
        self._trace_task: asyncio.Task[None] | None = None
        self._trace_stop = asyncio.Event()
        self._trace_session: str | None = None
        self._trace_restart = asyncio.Event()

    def start_trace(self, sink: Any) -> None:
        """Start a dedicated gateway subscription mirroring every event.

        ``sink`` receives a short, projected row for each live event. Trace is
        operator-only: the caller checks ``trace_enabled()`` before invoking
        this, and a remote invoke has no path to it.
        """
        if self._trace_task is not None and not self._trace_task.done():
            return
        self._trace_stop.clear()
        self._trace_restart.clear()

        async def loop() -> None:
            while not self._trace_stop.is_set():
                transport = NoiseTransport()
                try:
                    cookies = load_cookies(self.cookie_path)
                    headers = {
                        "Cookie": cookies,
                        "User-Agent": UA,
                        "Referer": "https://muse.ai/",
                        "Origin": "https://muse.ai",
                        "Accept": "application/json",
                    }
                    await transport.connect(GATEWAY_WS_URL, headers)
                    body: dict[str, Any] = {
                        "capabilities": [
                            "chat_cancel", "delta_stream", "activity", "browser_activity"
                        ]
                    }
                    if self._trace_session:
                        body["session_id"] = self._trace_session

                    def on_record(record: dict[str, Any]) -> None:
                        if self._trace_stop.is_set():
                            return
                        try:
                            sink(_trace_record(record))
                        except Exception:  # noqa: BLE001 - a broken sink never kills the stream
                            pass

                    await transport.subscribe(
                        "chat.subscribe", body=body, on_record=on_record, stop=self._trace_stop
                    )
                except asyncio.CancelledError:
                    raise
                except Exception:
                    log.debug("trace subscription dropped; reconnecting")
                finally:
                    await transport.close()
                if self._trace_stop.is_set():
                    return
                self._trace_restart.clear()
                try:
                    await asyncio.wait_for(
                        asyncio.gather(
                            self._trace_stop.wait(), self._trace_restart.wait()
                        ),
                        timeout=3,
                    )
                except TimeoutError:
                    pass

        self._trace_task = asyncio.create_task(loop(), name="muse-trace")

    async def stop_trace(self) -> None:
        self._trace_stop.set()
        task = self._trace_task
        if task is None:
            return
        try:
            await asyncio.wait_for(task, timeout=5)
        except (TimeoutError, asyncio.CancelledError):
            task.cancel()
            with suppress(Exception):
                await task
        self._trace_task = None

    def capabilities(self) -> frozenset[str]:
        # "code" is intentional: the personal muse.ai agent is the default
        # engine for coding prompts; Muse Code remains explicit opt-in.
        return frozenset({"chat", "code", "goals", "ideas", "feed", "sessions"})

    async def health(self) -> Health:
        """Report jar presence, permissions and the hatch_sess key only.

        The jar is read to check that the auth cookie is present, but cookie
        *values* are never returned, logged or exposed in the detail string.
        """
        try:
            present = self.cookie_path.exists()
        except OSError:
            return Health(status="unavailable", detail="cannot inspect cookie file")
        if not present:
            return Health(
                status="missing_auth",
                detail="no cookie file at the configured path; run: muse-cli auth export",
            )
        try:
            mode = stat.S_IMODE(self.cookie_path.stat().st_mode)
        except OSError:
            return Health(status="unavailable", detail="cannot inspect cookie file")
        if mode != 0o600:
            return Health(status="degraded", detail="cookie file must be mode 0600")
        if "hatch_sess" not in _cookie_keys(self.cookie_path):
            return Health(
                status="missing_auth", detail="cookie jar has no hatch_sess cookie"
            )
        return Health(status="ok")

    async def _ensure_connected(self) -> None:
        if self._connected:
            return
        async with self._connect_lock:
            if self._connected:
                return
            cookies = load_cookies(self.cookie_path)
            headers = {
                "Cookie": cookies,
                "User-Agent": UA,
                "Referer": "https://muse.ai/",
                "Origin": "https://muse.ai",
                "Accept": "application/json",
            }
            try:
                await self._transport.connect(GATEWAY_WS_URL, headers)
            except Exception as exc:  # never surface cookie-bearing exception text
                log.error("gateway connect failed: %s", type(exc).__name__)
                raise GatewayError(-1) from None
            self._connected = True

    async def _drop_connection(self) -> None:
        """Forget a failed connection so the next call reconnects cleanly."""
        self._connected = False
        try:
            await self._transport.close()
        except Exception:
            log.debug("transport close after failed call")

    async def _send(self, payload: dict[str, Any]) -> dict[str, Any]:
        """Call the transport without letting a secret into an error message.

        curl and gateway errors can embed the request URL (which carries the
        hatch token) or the Cookie header. Only the exception *type* is logged;
        callers receive a fixed ``GatewayError``. Cancellation is preserved.
        """
        await self._ensure_connected()
        try:
            return await self._transport.send(payload)
        except asyncio.CancelledError:
            await self._drop_connection()
            raise
        except BaseException as exc:
            await self._drop_connection()
            log.error("gateway call failed: %s", type(exc).__name__)
            raise GatewayError(-1) from None

    async def chat(self, req: ChatRequest) -> AsyncIterator[Chunk]:
        """Stream the reply the way the web UI does: preview first, final last.

        The gateway publishes a partial ``message.assistant`` event whose
        ``display_text`` grows before ``status`` becomes ``completed``. Polling
        history fast turns that into real ``text_delta`` chunks (a preview the
        user reads while the model writes), and ``activity.list`` supplies the
        web searches and file edits the model performed for this answer.
        ``send()`` keeps the old single-reply contract for CLI callers.
        """
        await self._ensure_connected()
        body: dict[str, Any] = {
            "items": [{"type": "text", "text": _prompt_from(req)}],
        }
        session_id = getattr(req, "session_id", None)
        scope = {"session_id": session_id} if session_id else {}
        if session_id:
            body["session_id"] = session_id
            if self._trace_session != session_id:
                self._trace_session = session_id
                self._trace_restart.set()

        # Scripted/offline transports expose only ``send`` and answer once.
        # Keep their exact legacy contract; only the real gateway transport
        # supports the multi-poll preview/activity stream.
        if not callable(getattr(self._transport, "_request", None)):
            result = await self._send({"route": ROUTE_CHAT_SEND, "body": body})
            text = _reply_text(result)
            if text:
                seq = _safe_seq(result.get("seq") if isinstance(result, dict) else None)
                data = {"seq": seq} if seq > 0 else {}
                yield Chunk(kind="final", text=text, data=data)
            else:
                yield Chunk(kind="error", data={"error": "empty gateway reply"})
            return

        baseline_raw = await self._transport._request(
            ROUTE_CHAT_HISTORY, body={"limit": 1, **scope}
        )
        baseline = max(
            (
                _safe_seq(event.get("seq"))
                for event in self._transport._history_events(baseline_raw)
            ),
            default=0,
        )
        send_ms = int(time.time() * 1000)
        send_raw = await self._transport._request(ROUTE_CHAT_SEND, body=body)

        seen: dict[int, str] = {}
        finished: set[int] = set()
        activities: set[tuple[str, str]] = set()
        deadline = time.monotonic() + _CHAT_POLL_TIMEOUT
        last_change = time.monotonic()
        sent_final = 0

        while time.monotonic() < deadline:
            await asyncio.sleep(_CHAT_STREAM_INTERVAL)
            try:
                raw = await self._transport._request(
                    ROUTE_CHAT_HISTORY, body={"limit": 12, **scope}
                )
                events = self._transport._history_events(raw)
            except Exception:  # noqa: BLE001 - a transient poll must not kill chat
                log.debug("history preview poll failed")
                events = []
            changed = False
            for event in sorted(events, key=lambda e: _safe_seq(e.get("seq"))):
                view = _assistant_event_view(event, baseline)
                if view is None:
                    continue
                text, completed, seq = view
                if completed:
                    if seq in finished:
                        continue
                    finished.add(seq)
                    sent_final += 1
                    changed = True
                    yield Chunk(kind="final", text=text, data={"seq": seq})
                else:
                    previous = seen.get(seq, "")
                    if text == previous:
                        continue
                    seen[seq] = text
                    changed = True
                    delta = text[len(previous) :] if text.startswith(previous) else text
                    if delta:
                        yield Chunk(kind="text_delta", text=delta, data={"seq": seq})

            try:
                act_raw = await self._transport._request(
                    _ACTIVITY_ROUTE, query={"limit": 6}
                )
                for row in _activity_rows(act_raw, send_ms):
                    key = (row["type"], row["title"])
                    if key in activities:
                        continue
                    activities.add(key)
                    changed = True
                    yield Chunk(kind="activity", data=row)
            except Exception:  # noqa: BLE001 - activity feed is optional
                pass

            if changed:
                last_change = time.monotonic()
            elif time.monotonic() - last_change >= _CHAT_STREAM_IDLE:
                # A gateway that only answers inline produces no history rows;
                # fall back to that answer instead of waiting the full deadline.
                break

        if not sent_final:
            direct = self._transport._reply_from_raw(send_raw, baseline=baseline)
            if direct:
                data = {"seq": direct[1]} if direct[1] > 0 else {}
                yield Chunk(kind="final", text=direct[0], data=data)
            else:
                yield Chunk(kind="error", data={"error": "empty gateway reply"})

    async def send(self, text: str, session_id: str | None = None) -> str:
        """Send one message and return the assistant reply text."""
        await self._ensure_connected()
        body: dict[str, Any] = {"items": [{"type": "text", "text": text}]}
        if session_id:
            body["session_id"] = session_id
        result = await self._send({"route": ROUTE_CHAT_SEND, "body": body})
        return _reply_text(result)

    async def _list(self, route: str, *keys: str) -> list[dict]:
        result = await self._send({"route": route})
        return _extract_list(result, *keys)

    async def goals(self) -> list[dict]:
        return await self._list(ROUTE_GOALS_LIST, "goals", "items", "result")

    async def ideas(self) -> list[dict]:
        return await self._list(ROUTE_IDEAS_LIST, "idea_cards", "ideas", "items", "result")

    async def feed(self) -> list[dict]:
        return await self._list(ROUTE_FEED_LIST, "units", "feed", "items", "result")

    async def sessions(self) -> list[dict]:
        return await self._list(ROUTE_SESSIONS_LIST, "sessions", "items", "result")

    async def close(self) -> None:
        await self.stop_trace()
        await self._transport.close()
        self._connected = False


# --- production transport ----------------------------------------------------


class NoiseTransport:
    """Real gateway transport: curl_cffi auth, Noise XX, protobuf envelopes."""

    def __init__(self, vm_id: str | None = None) -> None:
        self.vm_id = vm_id or os.environ.get("MUSE_VM_ID")
        self._session: Any | None = None
        self._noise: Any | None = None
        self._access_token: str | None = None
        self._stream = 1
        self._chunks: dict[int, dict[int, bytes]] = {}
        self._read_lock = asyncio.Lock()
        self._send_lock = asyncio.Lock()
        self._wake_count = 0

    # -- auth / connection ---------------------------------------------------

    @staticmethod
    def _auth_headers(cookies: str, access_token: str | None = None) -> dict[str, str]:
        headers = {
            "User-Agent": UA,
            "Referer": "https://muse.ai/",
            "Origin": "https://muse.ai",
            "Sec-Fetch-Site": "same-origin",
            "Sec-Fetch-Mode": "cors",
            "Sec-Fetch-Dest": "empty",
            "Accept": "application/json",
            "Content-Type": "application/json",
            "Cookie": cookies,
        }
        if access_token:
            headers["Authorization"] = f"Bearer {access_token}"
        return headers

    def _known_vm_id(self) -> str:
        """Return a previously known VM id from env/explicit id or the state file.

        Only an id is returned: no token, cookie or other credential is ever
        stored in or read from the state file. A file with loose permissions is
        ignored rather than trusted.
        """
        for candidate in (self.vm_id, os.environ.get("MUSE_VM_ID")):
            if isinstance(candidate, str) and candidate.strip():
                return candidate.strip()
        try:
            if stat.S_IMODE(VM_STATE_PATH.stat().st_mode) != 0o600:
                log.debug("vm id cache has loose permissions; ignored")
                return ""
            text = VM_STATE_PATH.read_text(encoding="utf-8").strip()
        except OSError:
            return ""
        return text

    @staticmethod
    def _remember_vm_id(vm_id: str) -> None:
        """Cache the VM id (never a token) after a successful connect."""
        if not isinstance(vm_id, str) or not vm_id.strip():
            return
        try:
            VM_STATE_PATH.parent.mkdir(parents=True, exist_ok=True, mode=0o700)
            fd = os.open(VM_STATE_PATH, os.O_WRONLY | os.O_CREAT | os.O_TRUNC, 0o600)
            with os.fdopen(fd, "w", encoding="utf-8") as handle:
                handle.write(vm_id.strip() + "\n")
            os.chmod(VM_STATE_PATH, 0o600)
        except OSError:
            # Cache writes are best-effort and never carry secret text.
            log.debug("vm id cache write failed")

    async def _authenticate(self, cookies: str) -> tuple[str, str]:
        """Return (vm_id, hatch_token); report only HTTP status on failure.

        Every blocking HTTP call runs in a worker thread so the event loop can
        keep serving other tasks while the gateway answers. A 200
        ``api/session`` without ``vm_id`` is the documented suspended-VM
        symptom: wake the last known VM, then re-fetch the session once before
        failing. Token values are never logged or placed in an error.
        """
        from curl_cffi import requests as rq

        headers = self._auth_headers(cookies)

        async def fetch_session() -> Any:
            return await asyncio.to_thread(
                rq.get,
                SESSION_ENDPOINT,
                headers=headers,
                impersonate="chrome",
                timeout=AUTH_TIMEOUT,
            )

        def vm_id_from(response: Any) -> str:
            if response.status_code != 200:
                raise NoiseAuthError(f"api/session status={response.status_code}")
            try:
                info = response.json()
            except ValueError:
                raise NoiseAuthError("api/session returned non-JSON") from None
            if not isinstance(info, dict) or not info.get("vm_id"):
                return ""
            return str(info["vm_id"])

        async def ensure_access_token() -> None:
            if self._access_token:
                return
            check = await asyncio.to_thread(
                rq.post,
                AUTH_CHECK_ENDPOINT,
                headers=headers,
                data=b"",
                impersonate="chrome",
                timeout=AUTH_TIMEOUT,
            )
            if check.status_code != 200:
                raise NoiseAuthError(f"auth/check status={check.status_code}")
            try:
                token = check.json()["access_token"]
            except (ValueError, KeyError, TypeError):
                raise NoiseAuthError("auth/check returned no access token") from None
            self._access_token = str(token)

        vm_id = vm_id_from(await fetch_session())
        if not vm_id:
            # Suspended VM: api/session answers 200 but has no vm_id yet.
            known = self._known_vm_id()
            if not known:
                raise GatewayError(-1)
            await ensure_access_token()
            if not await self._wake_vm(known, cookies):
                raise GatewayError(-1)
            vm_id = vm_id_from(await fetch_session())
            if not vm_id:
                raise GatewayError(-1)

        await ensure_access_token()
        token_response = await asyncio.to_thread(
            rq.post,
            HATCH_TOKEN_ENDPOINT,
            headers=self._auth_headers(cookies, self._access_token),
            json={"vmAddress": f"wss://{vm_id}.metaaivm.com/", "vmName": vm_id},
            impersonate="chrome",
            timeout=AUTH_TIMEOUT,
        )
        if token_response.status_code != 200:
            raise NoiseAuthError(f"hatch/token status={token_response.status_code}")
        try:
            return vm_id, str(token_response.json()["token"])
        except (ValueError, KeyError, TypeError):
            raise NoiseAuthError("hatch/token returned no token") from None

    @staticmethod
    def _vm_asleep_error(exc: BaseException) -> bool:
        """The edge answers 502 when the assigned VM is suspended."""
        text = str(exc).lower()
        return "502" in text or "refused websocket upgrade" in text

    async def _wake_vm(self, vm_id: str, cookies: str) -> bool:
        """Ask muse.ai to boot the VM; report only success, never a token."""
        from curl_cffi import requests as rq

        if not self._access_token:
            return False
        if self._wake_count >= _MAX_WAKE_ATTEMPTS:
            # Both _authenticate and the connect retry loop call this helper;
            # one transport-wide budget keeps the worst case under the TUI's
            # connect timeout no matter which path asked for a wake.
            log.warning("vm wake retry budget exhausted")
            return False
        self._wake_count += 1
        try:
            response = await asyncio.to_thread(
                rq.post,
                WAKE_ENDPOINT,
                headers=self._auth_headers(cookies, self._access_token),
                json={"vm_id": vm_id, "retry_count": 0},
                impersonate="chrome",
                timeout=_WAKE_POST_TIMEOUT,
            )
        except Exception:
            # A curl error can quote the request (and therefore the bearer
            # token): log only a fixed message and discard the exception.
            log.warning("vm wake request failed")
            return False
        return response.status_code == 200

    async def _open_websocket(self, url: str) -> Any:
        from curl_cffi import requests as rq
        from curl_cffi.requests import WebSocket

        websocket = WebSocket()
        try:
            # verify=True is required: curl_cffi defaults verify=None, which
            # disables TLS certificate verification entirely.
            await asyncio.to_thread(
                websocket.connect,
                url,
                impersonate="chrome",
                timeout=_WS_CONNECT_TIMEOUT,
                verify=True,
            )
        except rq.exceptions.CurlError as exc:
            # A failed upgrade can still leave a half-open socket behind.
            await asyncio.to_thread(websocket.close)
            if self._vm_asleep_error(exc):
                raise VmAsleepError("vm asleep") from None
            if isinstance(exc, rq.exceptions.Timeout):
                raise TimeoutError("gateway connect timed out") from None
            # curl_cffi puts the request URL in its error text, and that URL
            # carries ``auth_token=<hatch token>``. Never re-raise it verbatim.
            raise GatewayError(-1) from None
        except Exception:
            # Any other error can also embed the request URL; report a fixed
            # error instead of the exception text.
            await asyncio.to_thread(websocket.close)
            raise GatewayError(-1) from None
        except BaseException:
            # Includes asyncio.CancelledError: the socket must not outlive the
            # task that opened it, even when that task is cancelled.
            await asyncio.to_thread(websocket.close)
            raise
        return websocket

    async def connect(self, ws_url: str, headers: dict[str, str]) -> NoiseTransport:
        cookies = headers.get("Cookie", "")
        vm_id, hatch_token = await self._authenticate(cookies)
        self.vm_id = self.vm_id or vm_id
        url = (
            f"{ws_url}?vm_id={urllib.parse.quote(self.vm_id, safe='')}"
            f"&auth_token={urllib.parse.quote(hatch_token, safe='')}"
        )
        session = None
        for attempt in range(_MAX_CONNECT_ATTEMPTS):
            try:
                session = await self._open_websocket(url)
                break
            except VmAsleepError as exc:
                # Typed signal from a real curl_cffi 502/upgrade refusal.
                if attempt >= len(_WAKE_DELAYS):
                    raise
                if not await self._wake_vm(vm_id, cookies):
                    raise exc from None
                log.info("vm wake requested; retrying gateway connection")
                await asyncio.sleep(_WAKE_DELAYS[attempt])
            except Exception as exc:
                # Legacy compatibility: injected fakes may still raise a plain
                # exception whose text carries the 502 symptom. Everything else
                # fails fast; an arbitrary exception is never treated as sleep.
                if not self._vm_asleep_error(exc) or attempt >= len(_WAKE_DELAYS):
                    raise
                if not await self._wake_vm(vm_id, cookies):
                    raise
                log.info("vm wake requested; retrying gateway connection")
                await asyncio.sleep(_WAKE_DELAYS[attempt])
        if session is None:  # pragma: no cover - the loop raises before this
            raise GatewayError(-1)
        noise = _new_initiator(os.urandom(32))
        try:
            await asyncio.to_thread(
                session.send_bytes, bytes(noise.write_message(b"")), timeout=_IO_TIMEOUT
            )
            message2, _flags = await asyncio.to_thread(session.recv, timeout=_IO_TIMEOUT)
            noise.read_message(bytes(message2))
            await asyncio.to_thread(
                session.send_bytes, bytes(noise.write_message(b"")), timeout=_IO_TIMEOUT
            )
            if not noise.handshake_finished:
                raise NoiseAuthError("noise handshake did not finish")
        except BaseException:
            await asyncio.to_thread(session.close)
            raise
        self._session = session
        self._noise = noise
        # Only a fully established connection earns a cached VM id. The file is
        # 0600 and holds the id alone -- never a token or cookie value.
        self._remember_vm_id(self.vm_id or vm_id)
        return self

    # -- framing -------------------------------------------------------------

    async def _send_envelope(self, service_id: int, frame_bytes: bytes) -> None:
        _, classes = load_protobuf()
        outer = classes["ServiceRequest"](service=service_id, payload=bytes(frame_bytes))
        chunk_id = struct.unpack("<q", os.urandom(8))[0]
        transport_frame = classes["NoiseTransportFrame"](
            chunk_id=chunk_id,
            chunk_index=0,
            total_chunks=1,
            payload=outer.SerializeToString(),
        )
        assert self._noise is not None and self._session is not None
        ciphertext = bytes(self._noise.encrypt(transport_frame.SerializeToString()))
        # A streamed exchange can write many frames; bound every write so a
        # wedged socket cannot block the caller past the exchange deadline.
        await asyncio.to_thread(self._session.send_bytes, ciphertext, timeout=_IO_TIMEOUT)

    def _read_service_frame(
        self, session: Any | None = None, noise: Any | None = None, deadline: float | None = None
    ) -> Any:
        """Decrypt one reply, buffering split frames by their chunk_id.

        Reads are serialized by the caller via ``_read_lock`` so a stateful
        Noise decrypt can never be interleaved with another reader.
        """
        session = session if session is not None else self._session
        noise = noise if noise is not None else self._noise
        if session is None or noise is None:
            raise GatewayError(-1)
        _, classes = load_protobuf()
        while True:
            remaining = None if deadline is None else deadline - time.monotonic()
            if remaining is not None and remaining <= 0:
                raise TimeoutError("gateway response timed out")
            try:
                data, _flags = session.recv(timeout=remaining)
            except TimeoutError:
                raise
            except Exception:
                log.debug("gateway recv timed out")
                raise TimeoutError("gateway response timed out") from None
            plaintext = bytes(noise.decrypt(bytes(data)))
            transport_frame = classes["NoiseTransportFrame"]()
            transport_frame.ParseFromString(plaintext)
            payload = reassemble_chunk(
                self._chunks,
                int(transport_frame.chunk_id),
                int(transport_frame.chunk_index),
                int(transport_frame.total_chunks),
                bytes(transport_frame.payload),
            )
            if payload is None:
                continue
            response = classes["ServiceResponse"]()
            response.ParseFromString(payload)
            service_frame = classes["ServiceFrame"]()
            service_frame.ParseFromString(response.payload)
            return service_frame

    async def _read_service_frame_async(
        self, session: Any | None = None, noise: Any | None = None, deadline: float | None = None
    ) -> Any:
        """Async path: run the blocking recv/decrypt/parse in a worker thread."""
        return await asyncio.to_thread(self._read_service_frame, session, noise, deadline)

    # -- request / response --------------------------------------------------

    async def _open(self, method: str, body: Any = None, query: Any = None) -> int:
        routes = _routes()
        real = _ROUTE_MAP.get(method, method)
        route = routes.get(real)
        if route is None:
            raise ValueError(f"unknown gateway method: {real}")
        path: str = route["path"]
        if query:
            qs = urllib.parse.urlencode(
                {key: value for key, value in query.items() if value is not None}, doseq=True
            )
            if qs:
                path += ("&" if "?" in path else "?") + qs
        if route.get("requestBody") == "empty":
            body = None
        raw = b"" if body is None else (body if isinstance(body, bytes) else json.dumps(body).encode())
        _, classes = load_protobuf()
        request = classes["ApplicationRequest"](
            verb=route["http"], path=path, body=raw, end_body=True
        )
        header = request.headers.add()
        header.key, header.value = "x-request-id", str(uuid.uuid4())
        if raw:
            header = request.headers.add()
            header.key, header.value = "content-type", "application/json"
        frame = classes["ServiceFrame"](stream_id=self._stream)
        frame.request.CopyFrom(request)
        stream_id = self._stream
        self._stream += 1
        service_id = _SERVICE_IDS.get(route.get("service", "daemon"), 0)
        await self._send_envelope(service_id, frame.SerializeToString())
        return stream_id

    async def _exchange(
        self,
        method: str,
        body: Any = None,
        query: Any = None,
        timeout: float = DEFAULT_TIMEOUT,
    ) -> bytes:
        async with self._read_lock:
            async with self._send_lock:
                # The deadline covers the write as well as the streamed reads.
                deadline = time.monotonic() + timeout
                try:
                    stream_id = await self._open(method, body=body, query=query)
                    status: int | None = None
                    done = False
                    chunks: list[bytes] = []
                    errors: list[bytes] = []
                    while not done and time.monotonic() < deadline:
                        frame = await self._read_service_frame_async(deadline=deadline)
                        if frame.stream_id != stream_id:
                            continue
                        kind = frame.WhichOneof("kind")
                        if kind == "response":
                            status = int(frame.response.status)
                            data = bytes(frame.response.body)
                            (chunks if 200 <= status < 300 else errors).append(data)
                            done = bool(frame.response.end_body)
                        elif kind == "body_chunk" and status is not None:
                            data = bytes(frame.body_chunk.data)
                            (chunks if 200 <= status < 300 else errors).append(data)
                            done = bool(frame.body_chunk.end_body)
                        elif kind == "reset":
                            raise GatewayError(-1)
                    if status is None:
                        raise TimeoutError(f"no response for {method}")
                    if not 200 <= status < 300:
                        raise GatewayError(status)
                    if not done:
                        raise TimeoutError(f"{method} response did not finish")
                    return b"".join(chunks)
                except BaseException:
                    # A failed/timed-out exchange leaves a half-consumed stream
                    # and an out-of-sync Noise cipher. Drop the socket so the
                    # next call reconnects instead of reading garbage.
                    await self.close()
                    raise

    async def _request(self, method: str, body: Any = None, query: Any = None) -> bytes:
        routes = _routes()
        real = _ROUTE_MAP.get(method, method)
        route = routes.get(real, {})
        timeout = route.get("requestTimeoutMs", DEFAULT_TIMEOUT * 1000) / 1000
        if route.get("http") == "GET" and body is not None and query is None:
            query, body = body, None
        return await self._exchange(method, body=body, query=query, timeout=timeout)

    @staticmethod
    def _json_body(raw: bytes) -> Any:
        if not raw:
            return {}
        try:
            return json.loads(raw)
        except (ValueError, UnicodeDecodeError):
            raise GatewayError(-1) from None

    @staticmethod
    def _history_events(raw: bytes) -> list[dict[str, Any]]:
        """Unwrap a gateway history response into its chat_events list.

        The wire reply is ``{"ok": true, "result": {"chat_events": [...]}}``.
        Reading ``chat_events`` at the top level silently yielded an empty
        list, so chat.send polled until timeout even though Muse had already
        answered. Both the wrapped and bare shapes stay supported.
        """
        parsed = NoiseTransport._json_body(raw)
        result = parsed.get("result", parsed) if isinstance(parsed, dict) else parsed
        if not isinstance(result, dict):
            return []
        events = result.get("chat_events", [])
        if not isinstance(events, list):
            return []
        return [event for event in events if isinstance(event, dict)]

    @staticmethod
    def _reply_from_raw(raw: bytes, baseline: int = 0) -> tuple[str, int] | None:
        """Find an assistant reply in either gateway reply shape.

        One gateway answers ``chat.send`` with the text inline; the other only
        publishes it later as a ``chat.history`` event (bare or wrapped in
        ``result``). Events are checked first because they carry the real
        transcript seq; a text-only answer falls back to a safe seq of 0.
        """
        parsed = NoiseTransport._json_body(raw)
        holders: list[Any] = [parsed]
        if isinstance(parsed, dict) and isinstance(parsed.get("result"), dict):
            holders.append(parsed["result"])
        for holder in holders:
            if not isinstance(holder, dict):
                continue
            events = holder.get("chat_events")
            if not isinstance(events, list):
                continue
            for event in sorted(
                (item for item in events if isinstance(item, dict)),
                key=lambda item: _safe_seq(item.get("seq")),
            ):
                found = _assistant_event_reply(event, baseline)
                if found:
                    return found
        for holder in holders:
            # _reply_text also walks chat_events; skip those holders here so a
            # stale event cannot sneak past the baseline check via the text
            # fallback. Events are handled exclusively in the loop above.
            if not isinstance(holder, dict) or isinstance(holder.get("chat_events"), list):
                continue
            for wrapper in (holder, {"body": holder}):
                text = _reply_text(wrapper)
                if text:
                    seq = 0
                    for source in (holder.get("body"), holder):
                        if isinstance(source, dict) and "seq" in source:
                            seq = _safe_seq(source["seq"])
                            break
                    return text, seq
        return None

    # -- public transport interface -----------------------------------------

    async def send(self, payload: dict[str, Any]) -> dict[str, Any]:
        route = payload.get("route")
        if not isinstance(route, str) or route not in _ROUTE_MAP:
            raise ValueError("unsupported gateway route")
        if route == ROUTE_CHAT_SEND:
            return await self._chat_send(payload)
        raw = await self._request(route, body=payload.get("body"), query=payload.get("query"))
        parsed = self._json_body(raw)
        if isinstance(parsed, dict):
            if parsed.get("ok") is False:
                return {"status": 200, "body": parsed}
            return {"status": 200, "body": parsed.get("result", parsed)}
        return {"status": 200, "body": parsed}

    async def _chat_send(self, payload: dict[str, Any]) -> dict[str, Any]:
        """Send a message, then poll history for the genuine assistant reply.

        The baseline seq must be read first: a baseline of 0 would return an
        old reply as the new answer. Errors never include response bodies.
        """
        body = payload.get("body") or {}
        scope = {"session_id": body["session_id"]} if body.get("session_id") else {}
        history_body = {"limit": 1, **scope}
        baseline_raw = await self._request(ROUTE_CHAT_HISTORY, body=history_body)
        baseline = max(
            (_safe_seq(event.get("seq")) for event in self._history_events(baseline_raw)),
            default=0,
        )

        send_raw = await self._request(ROUTE_CHAT_SEND, body=body)
        direct = self._reply_from_raw(send_raw, baseline=baseline)
        if direct:
            return {"status": 200, "text": direct[0], "seq": direct[1]}

        deadline = time.monotonic() + _CHAT_POLL_TIMEOUT
        while time.monotonic() < deadline:
            await asyncio.sleep(1)
            raw = await self._request(ROUTE_CHAT_HISTORY, body={"limit": 15, **scope})
            found = self._reply_from_raw(raw, baseline=baseline)
            if found:
                # The real transcript seq keeps streamed messages at the end
                # of the TUI list; a local 1/2 would sort them above every
                # historical message and make the reply invisible.
                return {"status": 200, "text": found[0], "seq": found[1]}
        return {"status": 200, "text": ""}

    async def subscribe(
        self,
        method: str,
        body: dict[str, Any],
        on_record: Any,
        stop: Any,
        idle_s: float = 2.0,
    ) -> None:
        """Read one long-lived gateway subscription, calling ``on_record`` per line.

        Used only by trace mode on a dedicated transport: a subscription never
        reaches ``end_body`` until the gateway drops it, so it must not share
        the request/response stream of chat calls. Every read has a deadline
        and the caller's ``stop`` event ends the loop promptly.
        """
        sid = await self._open(method, body=body)
        buf = b""
        while not stop.is_set():
            try:
                frame = await self._read_service_frame_async(
                    deadline=time.monotonic() + idle_s
                )
            except TimeoutError:
                continue
            except asyncio.CancelledError:
                raise
            except Exception:  # noqa: BLE001 - a dropped stream ends the loop
                return
            if frame.stream_id != sid:
                continue
            kind = frame.WhichOneof("kind")
            if kind == "response":
                buf += bytes(frame.response.body)
                if frame.response.end_body and not buf:
                    return
            elif kind == "body_chunk":
                buf += bytes(frame.body_chunk.data)
                if frame.body_chunk.end_body:
                    pass
            elif kind == "reset":
                return
            while b"\n" in buf:
                line, buf = buf.split(b"\n", 1)
                if not line.strip():
                    continue
                try:
                    record = json.loads(line)
                except (ValueError, UnicodeDecodeError):
                    continue
                if isinstance(record, dict):
                    on_record(record)

    async def close(self) -> None:
        session = self._session
        self._session = None
        self._noise = None
        if session is None:
            return
        try:
            await asyncio.to_thread(session.close)
        except Exception as exc:  # noqa: BLE001 - best effort on shutdown
            log.debug("gateway close failed: %s", type(exc).__name__)


__all__ = [
    "NoiseEngine",
    "NoiseTransport",
    "NoiseAuthError",
    "GatewayError",
    "VmAsleepError",
    "load_cookies",
    "load_protobuf",
    "frame_payload",
    "reassemble_chunk",
    "ROUTE_CHAT_SEND",
    "ROUTE_CHAT_HISTORY",
    "ROUTE_GOALS_LIST",
    "ROUTE_IDEAS_LIST",
    "ROUTE_FEED_LIST",
    "ROUTE_SESSIONS_LIST",
]
