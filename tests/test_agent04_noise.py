"""Agent 04 hardening tests for the Noise gateway client.

Everything is offline: no gateway, no real cookie, no network. curl_cffi calls
are replaced with fakes and the only wire data is JSON produced in this file.
"""

from __future__ import annotations

import asyncio
import json
import logging
from pathlib import Path
from typing import Any

import pytest
from curl_cffi import requests as rq
from muse_cli_bridge.engines import noise as mod

_TOKEN = "AGENT04_TOKEN_SECRET_5d41c9"
_COOKIE_VALUE = "AGENT04_COOKIE_SECRET_2b77e1"
_WS_URL = "wss://example.invalid/v1/noise"


def run(coro: Any) -> Any:
    return asyncio.run(coro)


class _Response:
    def __init__(self, status_code: int, payload: Any = None) -> None:
        self.status_code = status_code
        self._payload = {} if payload is None else payload

    def json(self) -> Any:
        return self._payload


def _cookie_file(tmp_path: Path) -> Path:
    path = tmp_path / "cookies.txt"
    path.write_text(
        f"#HttpOnly_muse.ai\tTRUE\t/\tTRUE\t0\thatch_sess\t{_COOKIE_VALUE}\n",
        encoding="utf-8",
    )
    path.chmod(0o600)
    return path


def _events(payload: Any, *, wrapped: bool = True) -> bytes:
    """chat.history wire shape: bare chat_events or result.chat_events."""
    events = {"chat_events": payload}
    body = {"ok": True, "result": events} if wrapped else {"ok": True, **events}
    return json.dumps(body).encode()


def _scripted(replies: list[bytes]) -> tuple[mod.NoiseTransport, list[tuple]]:
    transport = mod.NoiseTransport()
    calls: list[tuple] = []

    async def fake_request(method: str, body=None, query=None) -> bytes:
        calls.append((method, body))
        assert replies, "unexpected extra gateway request"
        return replies.pop(0)

    transport._request = fake_request  # type: ignore[method-assign]
    return transport, calls


# -- safe seq fallback ---------------------------------------------------------


@pytest.mark.parametrize(
    ("value", "expected"),
    [
        (12, 12),
        ("13", 13),
        (" 14 ", 14),
        (15.0, 15),
        (-1, 0),
        ("-3", 0),
        ("abc", 0),
        (None, 0),
        (True, 0),
        (False, 0),
        (16.5, 0),
        ([1], 0),
    ],
)
def test_safe_seq_never_raises(value: Any, expected: int) -> None:
    assert mod._safe_seq(value) == expected
    assert mod._safe_seq(value, default=9) == (9 if expected == 0 else expected)


def test_gateway_error_never_interpolates_a_non_status() -> None:
    assert str(mod.GatewayError(503)) == "gateway status=503"
    err = mod.GatewayError(f"Bearer {_TOKEN}")  # type: ignore[arg-type]
    assert _TOKEN not in str(err)
    assert err.status == -1


# -- reply detection for both gateway shapes ----------------------------------


def test_assistant_event_reply_accepts_legacy_and_compact() -> None:
    legacy = {
        "seq": 11,
        "event_name": "message.assistant",
        "display_text": "legacy answer",
        "payload": {"status": "completed"},
    }
    compact = {"seq": 12, "role": "assistant", "text": "compact answer"}
    assert mod._assistant_event_reply(legacy) == ("legacy answer", 11)
    assert mod._assistant_event_reply(compact) == ("compact answer", 12)

    # Old replies, follow-ups and seq-less answers are rejected or fall back.
    assert mod._assistant_event_reply(compact, baseline=12) is None
    assert mod._assistant_event_reply({**compact, "reply_to_message_id": "old"}) is None
    assert (
        mod._assistant_event_reply({**compact, "payload": {"reply_to_message_id": "old"}}) is None
    )
    # A seq-less event cannot be proven newer than the baseline, so it is
    # ignored instead of returning a possibly stale reply.
    assert mod._assistant_event_reply({"role": "assistant", "text": "no seq"}) is None
    assert mod._assistant_event_reply("not a dict") is None


def test_reply_from_raw_detects_direct_and_history_shapes() -> None:
    direct = json.dumps({"status": 200, "body": {"text": "direct answer", "seq": 21}}).encode()
    assert mod.NoiseTransport._reply_from_raw(direct) == ("direct answer", 21)

    wrapped_result_text = json.dumps({"ok": True, "result": {"text": "result answer"}}).encode()
    assert mod.NoiseTransport._reply_from_raw(wrapped_result_text) == ("result answer", 0)

    assistant = {"seq": 31, "role": "assistant", "text": "wrapped answer"}
    assert mod.NoiseTransport._reply_from_raw(_events([assistant])) == ("wrapped answer", 31)
    assert mod.NoiseTransport._reply_from_raw(_events([assistant], wrapped=False)) == (
        "wrapped answer",
        31,
    )


def test_chat_send_accepts_direct_reply_in_send_response(monkeypatch: pytest.MonkeyPatch) -> None:
    transport, calls = _scripted(
        [
            _events([{"seq": 40, "role": "user"}]),
            json.dumps({"status": 200, "body": {"text": "instant", "seq": 41}}).encode(),
        ]
    )
    result = run(
        transport.send({"route": mod.ROUTE_CHAT_SEND, "body": {"session_id": "s", "items": []}})
    )
    assert result == {"status": 200, "text": "instant", "seq": 41}
    assert [name for name, _body in calls] == [mod.ROUTE_CHAT_HISTORY, mod.ROUTE_CHAT_SEND]


def test_chat_send_survives_malformed_seq_values(monkeypatch: pytest.MonkeyPatch) -> None:
    broken_user = {"seq": "not-a-number", "role": "user"}
    seq_less = {
        "seq": None,
        "role": "assistant",
        "event_name": "message.assistant",
        "display_text": "stale without seq",
        "payload": {"status": "completed"},
    }
    fresh = {
        "seq": "42",
        "role": "assistant",
        "event_name": "message.assistant",
        "display_text": "valid answer",
        "payload": {"status": "completed"},
    }
    transport, _ = _scripted([_events([broken_user]), b"{}", _events([seq_less, fresh])])
    result = run(transport.send({"route": mod.ROUTE_CHAT_SEND, "body": {"items": []}}))
    assert result == {"status": 200, "text": "valid answer", "seq": 42}


def test_chat_send_still_ignores_bare_stale_events(monkeypatch: pytest.MonkeyPatch) -> None:
    stale = {"seq": 7, "role": "assistant", "text": "STALE"}
    fresh = {"seq": 10, "role": "assistant", "text": "FRESH"}
    transport, _ = _scripted(
        [
            _events([{"seq": 9, "role": "user"}]),
            b"{}",
            _events([stale]),
            _events([stale, fresh], wrapped=False),
        ]
    )
    result = run(transport.send({"route": mod.ROUTE_CHAT_SEND, "body": {"items": []}}))
    assert result == {"status": 200, "text": "FRESH", "seq": 10}


def test_engine_omits_invalid_seq_from_chunk_data(tmp_path: Path) -> None:
    from muse_cli_bridge.models import ChatRequest

    class Transport:
        async def connect(self, *_a: Any, **_k: Any) -> None:
            return None

        async def send(self, _payload: dict) -> dict:
            return {"status": 200, "body": {"text": "ok"}, "seq": "oops"}

        async def close(self) -> None:
            return None

    engine = mod.NoiseEngine(cookie_path=_cookie_file(tmp_path), transport=Transport())
    chunks = run(_collect(engine.chat(ChatRequest(messages=[{"role": "user", "content": "hi"}]))))
    finals = [chunk for chunk in chunks if chunk.kind == "final"]
    assert len(finals) == 1
    assert finals[0].data == {}


async def _collect(aiter: Any) -> list[Any]:
    return [item async for item in aiter]


# -- streamed I/O deadlines ---------------------------------------------------


def test_send_envelope_applies_io_timeout() -> None:
    class Session:
        def __init__(self) -> None:
            self.timeouts: list[float] = []

        def send_bytes(self, _data: bytes, timeout: float | None = None) -> None:
            self.timeouts.append(timeout if timeout is not None else -1.0)

    class Noise:
        def encrypt(self, data: bytes) -> bytes:
            return bytes(data)

    session = Session()
    transport = mod.NoiseTransport()
    transport._session = session
    transport._noise = Noise()
    run(transport._send_envelope(0, b"frame"))
    assert session.timeouts == [mod._IO_TIMEOUT]


def test_exchange_closes_socket_on_timeout(monkeypatch: pytest.MonkeyPatch) -> None:
    transport = mod.NoiseTransport()

    async def fake_open(*_a: Any, **_k: Any) -> int:
        return 1

    async def fake_read(*_a: Any, **_k: Any) -> Any:
        raise TimeoutError("gateway response timed out")

    monkeypatch.setattr(transport, "_open", fake_open)
    monkeypatch.setattr(transport, "_read_service_frame_async", fake_read)

    class Session:
        closed = False

        def close(self) -> None:
            self.closed = True

    session = Session()
    transport._session = session
    with pytest.raises(TimeoutError):
        run(transport._exchange("chat.history", timeout=0.01))
    assert session.closed is True
    assert transport._session is None
    assert transport._noise is None


def test_exchange_closes_socket_on_gateway_error(monkeypatch: pytest.MonkeyPatch) -> None:
    transport = mod.NoiseTransport()

    async def fake_open(*_a: Any, **_k: Any) -> int:
        return 1

    async def fake_read(*_a: Any, **_k: Any) -> Any:
        raise mod.GatewayError(500)

    monkeypatch.setattr(transport, "_open", fake_open)
    monkeypatch.setattr(transport, "_read_service_frame_async", fake_read)

    class Session:
        closed = False

        def close(self) -> None:
            self.closed = True

    session = Session()
    transport._session = session
    with pytest.raises(mod.GatewayError):
        run(transport._exchange("chat.history", timeout=0.01))
    assert session.closed is True


def test_chat_poll_respects_named_deadline(monkeypatch: pytest.MonkeyPatch) -> None:
    transport, _ = _scripted([])
    polls: list[dict] = []

    async def fake_request(method: str, body=None, query=None) -> bytes:
        if method == mod.ROUTE_CHAT_HISTORY and body.get("limit") == 15:
            polls.append(body)
        return b"{}"

    monkeypatch.setattr(transport, "_request", fake_request)
    monkeypatch.setattr(mod, "_CHAT_POLL_TIMEOUT", 0.04)
    real_sleep = asyncio.sleep

    async def fast_sleep(_delay: float) -> None:
        await real_sleep(0.01)

    monkeypatch.setattr(mod.asyncio, "sleep", fast_sleep)
    result = run(transport.send({"route": mod.ROUTE_CHAT_SEND, "body": {"items": []}}))
    assert result == {"status": 200, "text": ""}
    assert 2 <= len(polls) <= 8


# -- websocket close on every error path --------------------------------------


def test_open_websocket_closes_and_hides_token_on_curl_error(
    monkeypatch: pytest.MonkeyPatch, caplog: pytest.LogCaptureFixture
) -> None:
    import curl_cffi.requests as ccr

    closed: list[bool] = []

    class FakeWebSocket:
        def connect(self, *_a: Any, **_k: Any) -> None:
            raise rq.exceptions.CurlError(f"curl failed for wss://x/?auth_token={_TOKEN}")

        def close(self) -> None:
            closed.append(True)

    monkeypatch.setattr(ccr, "WebSocket", FakeWebSocket)
    with caplog.at_level(logging.DEBUG):
        with pytest.raises(mod.GatewayError) as exc:
            run(mod.NoiseTransport()._open_websocket(_WS_URL))
    assert _TOKEN not in str(exc.value)
    assert _TOKEN not in caplog.text
    assert closed == [True]


def test_open_websocket_closes_on_generic_error_and_cancellation(
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    import curl_cffi.requests as ccr

    closed: list[bool] = []

    class FakeWebSocket:
        error: BaseException = RuntimeError("plain failure")

        def connect(self, *_a: Any, **_k: Any) -> None:
            raise self.error

        def close(self) -> None:
            closed.append(True)

    monkeypatch.setattr(ccr, "WebSocket", FakeWebSocket)
    with pytest.raises(mod.GatewayError):
        run(mod.NoiseTransport()._open_websocket(_WS_URL))
    assert closed == [True]

    FakeWebSocket.error = asyncio.CancelledError()
    with pytest.raises(asyncio.CancelledError):
        run(mod.NoiseTransport()._open_websocket(_WS_URL))
    assert closed == [True, True]


def test_connect_handshake_failure_closes_websocket(monkeypatch: pytest.MonkeyPatch) -> None:
    closed: list[bool] = []

    class Session:
        def send_bytes(self, *_a: Any, **_k: Any) -> None:
            return None

        def recv(self, *_a: Any, **_k: Any) -> tuple[bytes, int]:
            return b"message2", 0

        def close(self) -> None:
            closed.append(True)

    class BadNoise:
        def write_message(self, _payload: bytes) -> bytes:
            return b"noise"

        def read_message(self, _payload: bytes) -> None:
            raise RuntimeError("bad handshake payload")

    async def fake_auth(_self: Any, _cookies: str) -> tuple[str, str]:
        return "vm1", _TOKEN

    async def fake_open(_self: Any, _url: str) -> Any:
        return Session()

    monkeypatch.setattr(mod.NoiseTransport, "_authenticate", fake_auth)
    monkeypatch.setattr(mod.NoiseTransport, "_open_websocket", fake_open)
    monkeypatch.setattr(mod, "_new_initiator", lambda _seed: BadNoise())
    with pytest.raises(RuntimeError, match="bad handshake"):
        run(mod.NoiseTransport().connect(_WS_URL, {"Cookie": _COOKIE_VALUE}))
    assert closed == [True]


# -- no cookie/token in exception text ----------------------------------------


class _ExplodingTransport:
    def __init__(self, error: BaseException) -> None:
        self.error = error
        self.closed = False

    async def connect(self, *_a: Any, **_k: Any) -> None:
        return None

    async def send(self, _payload: dict) -> dict:
        raise self.error

    async def close(self) -> None:
        self.closed = True


def test_engine_sanitizes_transport_errors_and_drops_connection(tmp_path: Path) -> None:
    transport = _ExplodingTransport(RuntimeError(f"cookie={_COOKIE_VALUE} auth_token={_TOKEN}"))
    engine = mod.NoiseEngine(cookie_path=_cookie_file(tmp_path), transport=transport)
    with pytest.raises(mod.GatewayError) as exc:
        run(engine.send("hello"))
    assert _TOKEN not in str(exc.value)
    assert _COOKIE_VALUE not in str(exc.value)
    assert transport.closed is True
    assert engine._connected is False


def test_engine_preserves_cancellation(tmp_path: Path) -> None:
    transport = _ExplodingTransport(asyncio.CancelledError())
    engine = mod.NoiseEngine(cookie_path=_cookie_file(tmp_path), transport=transport)
    with pytest.raises(asyncio.CancelledError):
        run(engine.send("hello"))
    assert transport.closed is True
    assert engine._connected is False


# -- wake retry bounds --------------------------------------------------------


def test_wake_budget_is_shared_and_bounded(
    monkeypatch: pytest.MonkeyPatch, caplog: pytest.LogCaptureFixture
) -> None:
    posts: list[dict] = []

    def fake_post(_url: str, **kwargs: Any) -> _Response:
        posts.append(kwargs)
        return _Response(200)

    monkeypatch.setattr(rq, "post", fake_post)
    transport = mod.NoiseTransport()
    transport._access_token = _TOKEN
    with caplog.at_level(logging.DEBUG):
        outcomes = [
            run(transport._wake_vm("vm1", _COOKIE_VALUE)) for _ in range(mod._MAX_WAKE_ATTEMPTS + 2)
        ]
    assert outcomes == [True] * mod._MAX_WAKE_ATTEMPTS + [False, False]
    assert len(posts) == mod._MAX_WAKE_ATTEMPTS
    assert _TOKEN not in caplog.text
    assert _COOKIE_VALUE not in caplog.text


def test_connect_wake_retries_are_bounded(monkeypatch: pytest.MonkeyPatch) -> None:
    monkeypatch.setattr(mod, "_WAKE_DELAYS", (0, 0, 0))
    monkeypatch.setattr(mod, "_MAX_CONNECT_ATTEMPTS", len(mod._WAKE_DELAYS) + 1)
    attempts: list[str] = []
    wakes: list[str] = []

    async def fake_auth(self: Any, _cookies: str) -> tuple[str, str]:
        self._access_token = _TOKEN
        return "vm1", _TOKEN

    async def fake_open(_self: Any, url: str) -> Any:
        attempts.append(url)
        raise mod.VmAsleepError("vm asleep")

    async def fake_wake(_self: Any, vm_id: str, _cookies: str) -> bool:
        wakes.append(vm_id)
        return True

    monkeypatch.setattr(mod.NoiseTransport, "_authenticate", fake_auth)
    monkeypatch.setattr(mod.NoiseTransport, "_open_websocket", fake_open)
    monkeypatch.setattr(mod.NoiseTransport, "_wake_vm", fake_wake)

    with pytest.raises(mod.VmAsleepError):
        run(mod.NoiseTransport().connect(_WS_URL, {"Cookie": _COOKIE_VALUE}))
    assert len(attempts) == mod._MAX_CONNECT_ATTEMPTS
    assert len(wakes) == len(mod._WAKE_DELAYS)
