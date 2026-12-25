"""Offline tests for the Noise personal-agent engine.

No live gateway, no real cookie and no network are used: the gateway client is
driven through an injectable transport with scripted replies. The only crypto
is a purely local Noise XX handshake between two self-generated keypairs.
"""

from __future__ import annotations

import asyncio
import json
import logging
import os
import stat
import threading
from pathlib import Path

import pytest
from muse_cli_bridge.models import ChatRequest

COOKIE_SENTINEL = "SENTINEL_COOKIE_VALUE_9f3a2b"


@pytest.fixture(autouse=True)
def _isolate_vm_state(monkeypatch: pytest.MonkeyPatch, tmp_path: Path) -> None:
    """A successful connect caches a VM id: keep it off the real HOME."""
    from muse_cli_bridge.engines import noise as mod

    monkeypatch.setattr(mod, "VM_STATE_PATH", tmp_path / "vm_id")


def _netscape_cookie(value: str = COOKIE_SENTINEL) -> str:
    """A Netscape-format jar: the HttpOnly prefix is what curl writes."""
    return (
        "# Netscape HTTP Cookie File\n"
        f"#HttpOnly_muse.ai\tTRUE\t/\tTRUE\t0\thatch_sess\t{value}\n"
        ".muse.ai\tTRUE\t/\tTRUE\t0\tdatr\tDatrValue\n"
    )


def _cookie_file(tmp_path: Path, *, mode: int = 0o600, text: str | None = None) -> Path:
    path = tmp_path / "cookies.txt"
    path.write_text(text if text is not None else _netscape_cookie(), encoding="utf-8")
    path.chmod(mode)
    return path


class FakeSession:
    """Minimal websocket stand-in: bytes go in, nothing comes back."""

    def __init__(self) -> None:
        self.sent: list[bytes] = []
        self.closed = False

    def send_bytes(self, data: bytes, timeout: int | None = None) -> None:
        self.sent.append(bytes(data))

    def recv(self, timeout: int | None = None) -> tuple[bytes, int]:
        return b"", 0

    def close(self) -> None:
        self.closed = True


class FakeTransport:
    """Scripted transport: consumes one reply per ``send`` call."""

    def __init__(self, replies: list[dict]) -> None:
        self.replies = list(replies)
        self.calls: list[tuple] = []
        self.session = FakeSession()
        self.closed = False

    async def connect(self, ws_url: str, headers: dict) -> FakeSession:
        self.calls.append(("connect", ws_url, headers))
        return self.session

    async def send(self, payload: dict) -> dict:
        self.calls.append(("send", payload))
        if not self.replies:
            raise AssertionError("no scripted reply left")
        reply = self.replies.pop(0)
        if isinstance(reply, Exception):
            raise reply
        return reply

    async def close(self) -> None:
        self.closed = True


# -- cookie parsing ---------------------------------------------------------


def test_cookie_parse_from_netscape_fixture(tmp_path: Path) -> None:
    from muse_cli_bridge.engines.noise import load_cookies

    cookies = load_cookies(_cookie_file(tmp_path))
    assert f"hatch_sess={COOKIE_SENTINEL}" in cookies
    assert "datr=DatrValue" in cookies


def test_cookie_parse_requires_hatch_sess_without_leaking_value(tmp_path: Path) -> None:
    from muse_cli_bridge.engines.noise import NoiseAuthError, load_cookies

    path = _cookie_file(tmp_path, text=f"datr={COOKIE_SENTINEL}\n")
    with pytest.raises(NoiseAuthError) as exc:
        load_cookies(path)
    assert COOKIE_SENTINEL not in str(exc.value)


# -- health -----------------------------------------------------------------


def test_noise_health_without_cookie(tmp_path: Path) -> None:
    from muse_cli_bridge.engines.noise import NoiseEngine

    # No file at all: missing_auth, and nothing from a (different) cookie file
    # ever reaches the detail string.
    engine = NoiseEngine(cookie_path=tmp_path / "absent.txt", transport=FakeTransport([]))
    health = asyncio_run(engine.health())
    assert health.status == "missing_auth"
    assert COOKIE_SENTINEL not in health.detail

    # A file with a loose mode is degraded; its value must not appear either.
    loose = _cookie_file(tmp_path, mode=0o644)
    degraded = asyncio_run(NoiseEngine(cookie_path=loose, transport=FakeTransport([])).health())
    assert degraded.status == "degraded"
    assert COOKIE_SENTINEL not in degraded.detail


def test_noise_health_ok_with_strict_mode(tmp_path: Path) -> None:
    from muse_cli_bridge.engines.noise import NoiseEngine

    engine = NoiseEngine(cookie_path=_cookie_file(tmp_path), transport=FakeTransport([]))
    assert asyncio_run(engine.health()).status == "ok"


# -- engine surface ---------------------------------------------------------


def test_noise_identity_and_capabilities() -> None:
    from muse_cli_bridge.engines.noise import NoiseEngine

    engine = NoiseEngine(cookie_path=Path("/nonexistent"), transport=FakeTransport([]))
    assert engine.name == "noise"
    assert engine.capabilities() == frozenset({"chat", "code", "goals", "ideas", "feed", "sessions"})


def test_chat_yields_final_from_scripted_reply(tmp_path: Path) -> None:
    from muse_cli_bridge.engines.noise import NoiseEngine

    reply = {"status": 200, "body": {"text": "hello back"}}
    transport = FakeTransport([reply])
    engine = NoiseEngine(cookie_path=_cookie_file(tmp_path), transport=transport)

    chunks = asyncio_run(
        collect(engine.chat(ChatRequest(messages=[{"role": "user", "content": "hi"}])))
    )
    finals = [c for c in chunks if c.kind == "final"]
    assert len(finals) == 1 and finals[0].text == "hello back"
    assert transport.calls[0][0] == "connect"
    assert transport.calls[1][1]["route"] == "chat.send"


def test_goals_returns_scripted_goals(tmp_path: Path) -> None:
    from muse_cli_bridge.engines.noise import NoiseEngine

    goals = [{"id": 1, "title": "ship it"}]
    transport = FakeTransport([{"status": 200, "body": {"goals": goals}}])
    engine = NoiseEngine(cookie_path=_cookie_file(tmp_path), transport=transport)
    assert asyncio_run(engine.goals()) == goals
    assert transport.calls[1][1]["route"] == "goals.list"


def test_ideas_feed_sessions_and_send(tmp_path: Path) -> None:
    from muse_cli_bridge.engines.noise import NoiseEngine

    transport = FakeTransport(
        [
            {"status": 200, "body": {"idea_cards": [{"id": "i1"}]}},
            {"status": 200, "body": {"units": [{"id": "u1"}]}},
            {"status": 200, "body": {"sessions": [{"session_id": "s1"}]}},
            {"status": 200, "body": {"reply": "answering"}},
        ]
    )
    engine = NoiseEngine(cookie_path=_cookie_file(tmp_path), transport=transport)
    assert asyncio_run(engine.ideas()) == [{"id": "i1"}]
    assert asyncio_run(engine.feed()) == [{"id": "u1"}]
    assert asyncio_run(engine.sessions()) == [{"session_id": "s1"}]
    assert asyncio_run(engine.send("question", session_id="s1")) == "answering"
    assert [c[1]["route"] for c in transport.calls[1:]] == [
        "ideas.list",
        "feed.list",
        "sessions.list",
        "chat.send",
    ]


def test_close_closes_transport(tmp_path: Path) -> None:
    from muse_cli_bridge.engines.noise import NoiseEngine

    transport = FakeTransport([])
    engine = NoiseEngine(cookie_path=_cookie_file(tmp_path), transport=transport)
    asyncio_run(engine.close())
    assert transport.closed is True


# -- real protocol crypto / framing (local only, never a gateway) -----------


def test_noise_crypto_frame_roundtrip() -> None:
    """Self-generated XX keypairs handshake, then encrypt/decrypt a frame."""
    from muse_cli_bridge.engines.noise import (
        _handshake_in_memory,
        _new_initiator,
        _new_responder,
        frame_payload,
    )
    initiator = _new_initiator(os.urandom(32))
    responder = _new_responder(os.urandom(32))
    _handshake_in_memory(initiator, responder)
    assert initiator.handshake_finished and responder.handshake_finished

    wire = frame_payload(chunk_id=7, chunk_index=0, total_chunks=1, payload=b"payload-bytes")
    encrypted = bytes(initiator.encrypt(wire))
    assert encrypted != wire
    assert bytes(responder.decrypt(encrypted)) == wire


def test_chunk_reassembly_per_chunk_id() -> None:
    """Large replies share a chunk_id; other ids may interleave harmlessly."""
    from muse_cli_bridge.engines.noise import reassemble_chunk

    chunks: dict[int, dict[int, bytes]] = {}
    assert reassemble_chunk(chunks, 10, 0, 3, b"aa") is None
    assert reassemble_chunk(chunks, 11, 0, 1, b"other") == b"other"
    assert reassemble_chunk(chunks, 10, 2, 3, b"cc") is None
    assert reassemble_chunk(chunks, 10, 1, 3, b"bb") == b"aabbcc"
    assert chunks == {}


def test_encrypted_split_frame_reads_back(tmp_path: Path) -> None:
    """Decrypt + chunk-buffer + protobuf-parse a reply split across frames."""
    from muse_cli_bridge.engines.noise import (
        _handshake_in_memory,
        _new_initiator,
        _new_responder,
        frame_payload,
        load_protobuf,
    )

    pool, classes = load_protobuf()
    service_frame = classes["ServiceFrame"](stream_id=1)
    service_frame.response.CopyFrom(classes["ApplicationResponse"](status=200, body=b"ok", end_body=True))
    response = classes["ServiceResponse"](payload=service_frame.SerializeToString())

    initiator = _new_initiator(os.urandom(32))
    responder = _new_responder(os.urandom(32))
    _handshake_in_memory(initiator, responder)

    blob = response.SerializeToString()
    halves = (blob[: len(blob) // 2], blob[len(blob) // 2 :])
    incoming = [
        bytes(initiator.encrypt(frame_payload(42, i, 2, part))) for i, part in enumerate(halves)
    ]

    class SplitSession:
        def __init__(self) -> None:
            self.queue = list(incoming)

        def recv(self, timeout=None):
            return self.queue.pop(0), 0

    from muse_cli_bridge.engines.noise import NoiseTransport

    transport = NoiseTransport()
    transport._session = SplitSession()
    transport._noise = responder
    parsed = transport._read_service_frame()
    assert parsed.stream_id == 1
    assert parsed.response.status == 200
    assert bytes(parsed.response.body) == b"ok"


# -- fix round 1: health must check the hatch_sess key, not just the mode ----


def test_health_requires_hatch_sess_key_without_leaking_value(tmp_path: Path) -> None:
    from muse_cli_bridge.engines.noise import NoiseEngine

    value = "DATR_ONLY_SENTINEL_7c1d"
    jar = tmp_path / "jar.txt"
    jar.write_text(
        "#HttpOnly_muse.ai\tTRUE\t/\tTRUE\t0\tdatr\t" + value + "\n", encoding="utf-8"
    )
    jar.chmod(0o600)
    health = asyncio_run(NoiseEngine(cookie_path=jar, transport=FakeTransport([])).health())
    assert health.status == "missing_auth"
    assert value not in health.detail

    plain = tmp_path / "plain.txt"
    plain.write_text(f"datr={value}\n", encoding="utf-8")
    plain.chmod(0o600)
    health = asyncio_run(NoiseEngine(cookie_path=plain, transport=FakeTransport([])).health())
    assert health.status == "missing_auth"
    assert value not in health.detail

    # A loose mode still wins over a missing key, and leaks nothing either.
    plain.chmod(0o644)
    health = asyncio_run(NoiseEngine(cookie_path=plain, transport=FakeTransport([])).health())
    assert health.status == "degraded"
    assert value not in health.detail


# -- fix round 1: blocking I/O must run off the event loop --------------------


def test_async_authenticate_yields_to_event_loop(monkeypatch: pytest.MonkeyPatch) -> None:
    """A blocking HTTPS call must not freeze the loop that unblocks it."""
    from curl_cffi import requests as rq
    from muse_cli_bridge.engines.noise import NoiseAuthError, NoiseTransport

    gate = threading.Event()

    def blocking_get(*args, **kwargs):
        if not gate.wait(5):
            raise AssertionError("event loop never ran the gate-opening task")
        raise NoiseAuthError("stop after gate")

    monkeypatch.setattr(rq, "get", blocking_get)
    transport = NoiseTransport()

    async def scenario() -> None:
        async def open_gate() -> None:
            await asyncio.sleep(0.01)
            gate.set()

        runner = asyncio.create_task(open_gate())
        try:
            with pytest.raises(NoiseAuthError):
                await transport.connect(
                    "wss://example.invalid/v1/noise", {"Cookie": "hatch_sess=x"}
                )
        finally:
            await runner

    asyncio.run(asyncio.wait_for(scenario(), timeout=3))


def test_async_send_envelope_yields_to_event_loop() -> None:
    """A blocking websocket send must run in a worker thread."""
    from muse_cli_bridge.engines.noise import (
        NoiseTransport,
        _handshake_in_memory,
        _new_initiator,
        _new_responder,
    )

    initiator = _new_initiator(os.urandom(32))
    responder = _new_responder(os.urandom(32))
    _handshake_in_memory(initiator, responder)
    gate = threading.Event()

    class BlockingSession:
        def __init__(self) -> None:
            self.sent = b""

        def send_bytes(self, data: bytes, timeout=None) -> None:
            if not gate.wait(5):
                raise AssertionError("event loop never ran the gate-opening task")
            self.sent = bytes(data)

    session = BlockingSession()
    transport = NoiseTransport()
    transport._session = session
    transport._noise = initiator

    async def scenario() -> None:
        async def open_gate() -> None:
            await asyncio.sleep(0.01)
            gate.set()

        runner = asyncio.create_task(open_gate())
        try:
            await asyncio.wait_for(transport._send_envelope(0, b"frame"), timeout=3)
        finally:
            await runner

    asyncio.run(scenario())
    assert session.sent and responder.decrypt(session.sent)  # real encrypted frame


def test_async_read_frame_yields_to_event_loop() -> None:
    """A blocking websocket recv must run in a worker thread."""
    from muse_cli_bridge.engines.noise import (
        NoiseTransport,
        _handshake_in_memory,
        _new_initiator,
        _new_responder,
        frame_payload,
        load_protobuf,
    )

    _, classes = load_protobuf()
    service_frame = classes["ServiceFrame"](stream_id=1)
    service_frame.response.CopyFrom(
        classes["ApplicationResponse"](status=200, body=b"ok", end_body=True)
    )
    blob = classes["ServiceResponse"](
        payload=service_frame.SerializeToString()
    ).SerializeToString()

    initiator = _new_initiator(os.urandom(32))
    responder = _new_responder(os.urandom(32))
    _handshake_in_memory(initiator, responder)
    wire = bytes(initiator.encrypt(frame_payload(9, 0, 1, blob)))
    gate = threading.Event()

    class BlockingSession:
        def recv(self, timeout=None):
            if not gate.wait(5):
                raise AssertionError("event loop never ran the gate-opening task")
            return wire, 0

    transport = NoiseTransport()
    transport._session = BlockingSession()
    transport._noise = responder

    async def scenario() -> None:
        async def open_gate() -> None:
            await asyncio.sleep(0.01)
            gate.set()

        runner = asyncio.create_task(open_gate())
        try:
            parsed = await asyncio.wait_for(
                transport._read_service_frame_async(), timeout=3
            )
            assert parsed.stream_id == 1
            assert bytes(parsed.response.body) == b"ok"
        finally:
            await runner

    asyncio.run(scenario())


# -- tiny async helpers (keep the test file dependency-free) ----------------


def asyncio_run(coro):
    return asyncio.run(coro)


async def collect(aiter):
    return [item async for item in aiter]


# -- auto-wake for a suspended personal VM ------------------------------------


class _WakeSession:
    """Minimal sync WebSocket stand-in for the Noise handshake."""

    def __init__(self) -> None:
        self.closed = False

    def send_bytes(self, *_args: object, **_kwargs: object) -> None:
        return None

    def recv(self, *_args: object, **_kwargs: object) -> tuple[bytes, int]:
        return b"message2", 0

    def close(self) -> None:
        self.closed = True


class _WakeNoise:
    handshake_finished = True

    def write_message(self, _payload: bytes) -> bytes:
        return b"noise"

    def read_message(self, _payload: bytes) -> None:
        return None


def test_connect_auto_wakes_suspended_vm(monkeypatch: pytest.MonkeyPatch) -> None:
    """A 502 upgrade refusal must trigger a wake and one retry."""
    from muse_cli_bridge.engines import noise as mod

    monkeypatch.setattr(mod, "_WAKE_DELAYS", (0, 0, 0))
    attempts: list[str] = []
    wakes: list[tuple[str, str]] = []

    async def fake_auth(self: object, cookies: str) -> tuple[str, str]:
        self._access_token = "token"  # type: ignore[attr-defined]
        return "vm1", "token"

    async def fake_open(self: object, url: str) -> object:
        attempts.append(url)
        if len(attempts) == 1:
            raise RuntimeError("Refused WebSocket upgrade: 502")
        return _WakeSession()

    async def fake_wake(self: object, vm_id: str, cookies: str) -> bool:
        wakes.append((vm_id, cookies))
        return True

    monkeypatch.setattr(mod.NoiseTransport, "_authenticate", fake_auth)
    monkeypatch.setattr(mod.NoiseTransport, "_open_websocket", fake_open)
    monkeypatch.setattr(mod.NoiseTransport, "_wake_vm", fake_wake)
    monkeypatch.setattr(mod, "_new_initiator", lambda _seed: _WakeNoise())

    transport = mod.NoiseTransport()
    asyncio.run(transport.connect("wss://example.invalid/v1/noise", {"Cookie": "c"}))

    assert len(attempts) == 2
    assert wakes == [("vm1", "c")]


def test_connect_wake_failure_does_not_retry(monkeypatch: pytest.MonkeyPatch) -> None:
    """When the wake request fails, the original error is re-raised."""
    from muse_cli_bridge.engines import noise as mod

    attempts = 0

    async def fake_open(self: object, url: str) -> object:
        nonlocal attempts
        attempts += 1
        raise RuntimeError("Refused WebSocket upgrade: 502")

    async def fake_wake(self: object, vm_id: str, cookies: str) -> bool:
        return False

    monkeypatch.setattr(mod.NoiseTransport, "_authenticate",
                        lambda self, cookies: _async_auth(self))
    monkeypatch.setattr(mod.NoiseTransport, "_open_websocket", fake_open)
    monkeypatch.setattr(mod.NoiseTransport, "_wake_vm", fake_wake)

    async def _async_auth(self: object) -> tuple[str, str]:
        self._access_token = "token"  # type: ignore[attr-defined]
        return "vm1", "token"

    transport = mod.NoiseTransport()
    with pytest.raises(RuntimeError, match="502"):
        asyncio.run(transport.connect("wss://example.invalid/v1/noise", {"Cookie": "c"}))
    assert attempts == 1


def test_connect_non_502_error_is_not_woken(monkeypatch: pytest.MonkeyPatch) -> None:
    """Other failures must fail fast, without a wake request."""
    from muse_cli_bridge.engines import noise as mod

    calls = 0

    async def fake_open(self: object, url: str) -> object:
        nonlocal calls
        calls += 1
        raise RuntimeError("handshake failed")

    async def fake_wake(self: object, vm_id: str, cookies: str) -> bool:
        pytest.fail("wake must not be called for a non-502 error")

    async def fake_auth(self: object, cookies: str) -> tuple[str, str]:
        self._access_token = "token"  # type: ignore[attr-defined]
        return "vm1", "token"

    monkeypatch.setattr(mod.NoiseTransport, "_authenticate", fake_auth)
    monkeypatch.setattr(mod.NoiseTransport, "_open_websocket", fake_open)
    monkeypatch.setattr(mod.NoiseTransport, "_wake_vm", fake_wake)

    transport = mod.NoiseTransport()
    with pytest.raises(RuntimeError, match="handshake"):
        asyncio.run(transport.connect("wss://example.invalid/v1/noise", {"Cookie": "c"}))
    assert calls == 1


# -- fix wave B: typed 502, pre-loop wake, bounded retries ---------------------


class _Response:
    """Minimal curl_cffi response stand-in."""

    def __init__(self, status_code: int, payload: object = None) -> None:
        self.status_code = status_code
        self._payload = {} if payload is None else payload

    def json(self):
        return self._payload


def test_wake_vm_posts_exact_contract_and_hides_token(monkeypatch, caplog) -> None:
    from curl_cffi import requests as rq
    from muse_cli_bridge.engines import noise as mod

    token = "WAKE_BEARER_SECRET_DO_NOT_ECHO"
    calls: list[tuple[str, dict]] = []

    def fake_post(url: str, **kwargs) -> _Response:
        calls.append((url, kwargs))
        return _Response(200)

    monkeypatch.setattr(rq, "post", fake_post)
    transport = mod.NoiseTransport()
    transport._access_token = token
    with caplog.at_level(logging.DEBUG):
        assert asyncio.run(transport._wake_vm("vm1", COOKIE_SENTINEL)) is True

    assert len(calls) == 1
    url, kwargs = calls[0]
    assert url == "https://muse.ai/api/hatch/vm/wake"
    assert kwargs["json"] == {"vm_id": "vm1", "retry_count": 0}
    assert kwargs["impersonate"] == "chrome"
    assert kwargs["timeout"] == mod._WAKE_POST_TIMEOUT
    headers = kwargs["headers"]
    assert headers["Authorization"] == f"Bearer {token}"
    assert headers["Cookie"] == COOKIE_SENTINEL
    assert token not in caplog.text
    assert COOKIE_SENTINEL not in caplog.text


def test_wake_vm_non_200_and_exception_are_secret_free(monkeypatch, caplog) -> None:
    from curl_cffi import requests as rq
    from muse_cli_bridge.engines import noise as mod

    token = "WAKE_FAILURE_SECRET_DO_NOT_ECHO"
    monkeypatch.setattr(rq, "post", lambda *_a, **_k: _Response(503))
    transport = mod.NoiseTransport()
    transport._access_token = token
    with caplog.at_level(logging.DEBUG):
        assert asyncio.run(transport._wake_vm("vm1", COOKIE_SENTINEL)) is False
    assert "503" not in caplog.text
    assert token not in caplog.text

    def exploding_post(*_a, **_k):
        raise RuntimeError(f"Curl failed for Authorization: Bearer {token}")

    monkeypatch.setattr(rq, "post", exploding_post)
    with caplog.at_level(logging.DEBUG):
        assert asyncio.run(transport._wake_vm("vm1", COOKIE_SENTINEL)) is False
    assert token not in caplog.text
    assert "vm wake request failed" in caplog.text

    # No access token: no POST at all.
    monkeypatch.setattr(rq, "post", lambda *_a, **_k: pytest.fail("no POST expected"))
    assert asyncio.run(mod.NoiseTransport()._wake_vm("vm1", COOKIE_SENTINEL)) is False


def test_authenticate_wakes_on_missing_vm_id_then_refetches(monkeypatch, caplog) -> None:
    """api/session 200 without vm_id is handled BEFORE the websocket loop."""
    from curl_cffi import requests as rq
    from muse_cli_bridge.engines import noise as mod

    token = "AUTH_BEARER_SECRET_DO_NOT_ECHO"
    sessions = [_Response(200, {"ok": True}), _Response(200, {"vm_id": "vm-fresh"})]
    calls: list[tuple[str, str, dict]] = []

    def fake_get(url: str, **kwargs) -> _Response:
        calls.append(("GET", url, kwargs))
        return sessions.pop(0)

    def fake_post(url: str, **kwargs) -> _Response:
        calls.append(("POST", url, kwargs))
        if url == mod.AUTH_CHECK_ENDPOINT:
            return _Response(200, {"access_token": token})
        if url == mod.WAKE_ENDPOINT:
            return _Response(200)
        if url == mod.HATCH_TOKEN_ENDPOINT:
            return _Response(200, {"token": "HATCH_SECRET_DO_NOT_ECHO"})
        raise AssertionError(f"unexpected endpoint {url}")

    monkeypatch.setattr(rq, "get", fake_get)
    monkeypatch.setattr(rq, "post", fake_post)
    monkeypatch.setenv("MUSE_VM_ID", "vm-cached")

    transport = mod.NoiseTransport()
    with caplog.at_level(logging.DEBUG):
        vm_id, hatch = asyncio.run(transport._authenticate(COOKIE_SENTINEL))

    assert vm_id == "vm-fresh"
    assert hatch == "HATCH_SECRET_DO_NOT_ECHO"
    assert [url for method, url, _kw in calls if method == "GET"] == [
        mod.SESSION_ENDPOINT,
        mod.SESSION_ENDPOINT,
    ]
    assert [url for method, url, _kw in calls if method == "POST"] == [
        mod.AUTH_CHECK_ENDPOINT,
        mod.WAKE_ENDPOINT,
        mod.HATCH_TOKEN_ENDPOINT,
    ]
    wake_kwargs = [kw for method, url, kw in calls if url == mod.WAKE_ENDPOINT][0]
    assert wake_kwargs["json"] == {"vm_id": "vm-cached", "retry_count": 0}
    assert wake_kwargs["headers"]["Authorization"] == f"Bearer {token}"
    assert token not in caplog.text
    assert "HATCH_SECRET_DO_NOT_ECHO" not in caplog.text
    assert COOKIE_SENTINEL not in caplog.text


def test_authenticate_missing_vm_id_without_known_id_fails(
    monkeypatch, tmp_path: Path
) -> None:
    from curl_cffi import requests as rq
    from muse_cli_bridge.engines import noise as mod

    monkeypatch.delenv("MUSE_VM_ID", raising=False)
    monkeypatch.setattr(mod, "VM_STATE_PATH", tmp_path / "absent_vm_id")
    monkeypatch.setattr(rq, "get", lambda *_a, **_k: _Response(200, {"ok": True}))
    monkeypatch.setattr(rq, "post", lambda *_a, **_k: pytest.fail("no wake without an id"))

    with pytest.raises(mod.GatewayError):
        asyncio.run(mod.NoiseTransport()._authenticate(COOKIE_SENTINEL))


def test_known_vm_id_prefers_env_then_0600_cache(monkeypatch, tmp_path: Path) -> None:
    from muse_cli_bridge.engines import noise as mod

    path = tmp_path / "vm_id"
    path.write_text("vm-from-file\n", encoding="utf-8")
    path.chmod(0o600)
    monkeypatch.setattr(mod, "VM_STATE_PATH", path)
    monkeypatch.setenv("MUSE_VM_ID", "vm-from-env")
    assert mod.NoiseTransport()._known_vm_id() == "vm-from-env"

    monkeypatch.delenv("MUSE_VM_ID", raising=False)
    assert mod.NoiseTransport()._known_vm_id() == "vm-from-file"

    path.chmod(0o644)
    assert mod.NoiseTransport()._known_vm_id() == ""


def test_connect_caches_0600_vm_id_only_after_success(monkeypatch) -> None:
    from muse_cli_bridge.engines import noise as mod

    monkeypatch.setattr(mod, "_WAKE_DELAYS", (0, 0, 0))
    monkeypatch.setenv("MUSE_VM_ID", "")

    async def fake_auth(self: object, cookies: str) -> tuple[str, str]:
        self._access_token = "token"  # type: ignore[attr-defined]
        return "vm-cached-id", "token"

    async def fake_open(self: object, url: str) -> object:
        return _WakeSession()

    monkeypatch.setattr(mod.NoiseTransport, "_authenticate", fake_auth)
    monkeypatch.setattr(mod.NoiseTransport, "_open_websocket", fake_open)
    monkeypatch.setattr(mod, "_new_initiator", lambda _seed: _WakeNoise())

    asyncio.run(mod.NoiseTransport().connect("wss://example.invalid/v1/noise", {"Cookie": "c"}))

    assert mod.VM_STATE_PATH.read_text(encoding="utf-8").strip() == "vm-cached-id"
    assert stat.S_IMODE(mod.VM_STATE_PATH.stat().st_mode) == 0o600


def test_open_websocket_raises_typed_error_for_curl_502(monkeypatch) -> None:
    import curl_cffi.requests as ccr
    from curl_cffi import requests as rq
    from muse_cli_bridge.engines import noise as mod

    closed: list[bool] = []

    class FakeWebSocket:
        def connect(self, *_a, **_k):
            raise rq.exceptions.CurlError("Refused WebSocket upgrade: 502")

        def close(self):
            closed.append(True)

    monkeypatch.setattr(ccr, "WebSocket", FakeWebSocket)
    transport = mod.NoiseTransport()
    with pytest.raises(mod.VmAsleepError):
        asyncio.run(transport._open_websocket("wss://example.invalid/v1/noise"))
    assert closed == [True]


def test_open_websocket_maps_curl_timeout_without_typing_it_as_sleep(monkeypatch) -> None:
    import curl_cffi.requests as ccr
    from curl_cffi import requests as rq
    from muse_cli_bridge.engines import noise as mod

    class FakeWebSocket:
        def connect(self, *_a, **_k):
            raise rq.exceptions.Timeout("timed out")

        def close(self):
            return None

    monkeypatch.setattr(ccr, "WebSocket", FakeWebSocket)
    with pytest.raises(TimeoutError):
        asyncio.run(mod.NoiseTransport()._open_websocket("wss://example.invalid/v1/noise"))


def test_connect_retries_on_typed_vm_asleep(monkeypatch) -> None:
    from muse_cli_bridge.engines import noise as mod

    monkeypatch.setattr(mod, "_WAKE_DELAYS", (0, 0, 0))
    attempts = 0
    wakes: list[str] = []

    async def fake_auth(self: object, cookies: str) -> tuple[str, str]:
        self._access_token = "token"  # type: ignore[attr-defined]
        return "vm1", "token"

    async def fake_open(self: object, url: str) -> object:
        nonlocal attempts
        attempts += 1
        if attempts == 1:
            raise mod.VmAsleepError("vm asleep")
        return _WakeSession()

    async def fake_wake(self: object, vm_id: str, cookies: str) -> bool:
        wakes.append(vm_id)
        return True

    monkeypatch.setattr(mod.NoiseTransport, "_authenticate", fake_auth)
    monkeypatch.setattr(mod.NoiseTransport, "_open_websocket", fake_open)
    monkeypatch.setattr(mod.NoiseTransport, "_wake_vm", fake_wake)
    monkeypatch.setattr(mod, "_new_initiator", lambda _seed: _WakeNoise())

    asyncio.run(mod.NoiseTransport().connect("wss://example.invalid/v1/noise", {"Cookie": "c"}))
    assert attempts == 2
    assert wakes == ["vm1"]


def test_wake_retry_budget_stays_under_tui_timeout() -> None:
    """Worst-case wake+retry time must fit the TUI's 90s connect timeout."""
    from muse_cli_bridge.engines import noise as mod

    assert mod._WAKE_DELAYS == (1.0, 2.0, 3.0)
    assert mod._WS_CONNECT_TIMEOUT == 10.0
    assert mod._WAKE_POST_TIMEOUT == 8.0
    attempts = len(mod._WAKE_DELAYS) + 1
    retries = len(mod._WAKE_DELAYS)
    bound = (
        sum(mod._WAKE_DELAYS)
        + attempts * mod._WS_CONNECT_TIMEOUT
        + retries * mod._WAKE_POST_TIMEOUT
    )
    assert bound == 70.0
    assert bound < 90


# -- chat.send reply detection (gateway wraps history in "result") ------------


def _history_reply(events: list[dict]) -> bytes:
    """Exact wire shape observed from chat.history: ok + result.chat_events."""
    return json.dumps({"ok": True, "result": {"chat_events": events}}).encode()


def _scripted_transport(monkeypatch: pytest.MonkeyPatch, replies: list[bytes]):
    from muse_cli_bridge.engines.noise import NoiseTransport

    transport = NoiseTransport()
    calls: list[tuple] = []

    async def fake_request(method, body=None, query=None):
        calls.append((method, body))
        assert replies, "unexpected extra gateway request"
        return replies.pop(0)

    monkeypatch.setattr(transport, "_request", fake_request)
    return transport, calls


def test_chat_send_reads_wrapped_result_chat_events(monkeypatch: pytest.MonkeyPatch) -> None:
    """The real bug: Muse answered but the bridge polled until timeout."""
    from muse_cli_bridge.engines.noise import ROUTE_CHAT_HISTORY, ROUTE_CHAT_SEND

    user = {"seq": 910, "role": "user", "event_name": "message.user"}
    assistant = {
        "seq": 911,
        "role": "assistant",
        "event_name": "message.assistant",
        "reply_to_message_id": "",
        "display_text": "OK",
        "payload": {"status": "completed", "display_text": "OK"},
    }
    transport, calls = _scripted_transport(
        monkeypatch,
        [_history_reply([user]), b"{}", _history_reply([user, assistant])],
    )
    result = asyncio_run(
        transport.send(
            {"route": ROUTE_CHAT_SEND, "body": {"session_id": "s1", "items": []}}
        )
    )
    assert result == {"status": 200, "text": "OK", "seq": 911}
    assert [c[0] for c in calls] == [
        ROUTE_CHAT_HISTORY,
        ROUTE_CHAT_SEND,
        ROUTE_CHAT_HISTORY,
    ]
    assert calls[0][1]["limit"] == 1
    assert calls[2][1]["limit"] == 15
    assert calls[2][1]["session_id"] == "s1"


def test_chat_send_accepts_compact_assistant_event(monkeypatch: pytest.MonkeyPatch) -> None:
    from muse_cli_bridge.engines.noise import ROUTE_CHAT_SEND

    transport, _ = _scripted_transport(
        monkeypatch,
        [
            _history_reply([{"seq": 1, "role": "user"}]),
            b"{}",
            _history_reply(
                [
                    {"seq": 1, "role": "user", "text": "hi"},
                    {"seq": 2, "role": "assistant", "text": "compact OK"},
                ]
            ),
        ],
    )
    result = asyncio_run(
        transport.send({"route": ROUTE_CHAT_SEND, "body": {"items": []}})
    )
    assert result == {"status": 200, "text": "compact OK", "seq": 2}


def test_chat_send_ignores_stale_reply_below_baseline(monkeypatch: pytest.MonkeyPatch) -> None:
    from muse_cli_bridge.engines.noise import ROUTE_CHAT_SEND

    stale = {
        "seq": 7,
        "role": "assistant",
        "event_name": "message.assistant",
        "display_text": "STALE",
        "payload": {"status": "completed"},
    }
    # Baseline read returns seq 9: the older helper must never be returned.
    transport, _ = _scripted_transport(
        monkeypatch,
        [
            _history_reply([{"seq": 9, "role": "user"}]),
            b"{}",
            _history_reply([stale]),
            _history_reply(
                [
                    stale,
                    {
                        "seq": 10,
                        "role": "assistant",
                        "event_name": "message.assistant",
                        "display_text": "FRESH",
                        "payload": {"status": "completed"},
                    },
                ]
            ),
        ],
    )
    result = asyncio_run(
        transport.send({"route": ROUTE_CHAT_SEND, "body": {"items": []}})
    )
    assert result == {"status": 200, "text": "FRESH", "seq": 10}


def test_reply_text_accepts_compact_chat_events() -> None:
    from muse_cli_bridge.engines.noise import _reply_text

    assert _reply_text(
        {
            "body": {
                "chat_events": [
                    {"seq": 2, "role": "assistant", "text": "compact reply"},
                ]
            }
        }
    ) == "compact reply"
