"""Noise XX device link: register, receive invokes, answer with results.

The transport reuses the gateway Noise XS and curl_cffi websocket machinery
from :mod:`muse_cli_bridge.engines.noise`; only the connection setup differs
(the device link authenticates with a bearer token, not a cookie). Invokes are
deduplicated, bounded to four concurrent executions, watchdogged, and their
results are sent at most once per id. Nothing here logs an argument or value.
"""

from __future__ import annotations

import asyncio
import inspect
import logging
import os
import random
import re
import socket
import sys
import time
import urllib.parse
import uuid
from collections import OrderedDict, deque
from collections.abc import Callable
from contextlib import suppress
from pathlib import Path
from typing import Any

from ..engines.noise import NoiseTransport, _new_initiator
from .dedupe import DedupeJournal
from .framing import (
    ControlMessageDecoder,
    FrameAssembler,
    FrameError,
    application_request,
    body_chunk_frame,
    decode_service,
    decode_service_frame,
    encode_control_message,
    encode_service,
    new_chunk_id,
    safe_error_code,
)
from .tools import DEFAULT_COMMANDS, MUTATING_COMMANDS, DeviceTools

# commands_v2 advertised in link.register comes from DEFAULT_COMMANDS. Wave 1
# additions registered there: code.delete, code.rename, code.mkdir, code.copy,
# code.search, file.info, git.status, git.diff (plus the pty/timeout_s options
# on system.run). Mutating names are also in MUTATING_COMMANDS for the dedupe
# journal; the read-only ones never request an approval.

log = logging.getLogger(__name__)

GATEWAY_WS_URL = "wss://hatch.metaaivm.com/v1/noise"
CONTROL_PATH = "/link-control"
DEVICE_PLATFORM = (
    "windows" if sys.platform.startswith("win") else "darwin" if sys.platform == "darwin" else "linux"
)
DEVICE_VERSION = "0.1.0"
DEVICE_FAMILY = "homehub"
DEVICE_MODEL = "cli"
MAX_COMPLETED = 128
MAX_QUEUE = 64
MAX_SEEN = 8192
MAX_INVOKE_ID = 256
DEFAULT_TIMEOUT_S = 120.0
MAX_TIMEOUT_S = 600.0
_SAFE_VM_ID = re.compile(r"[A-Za-z0-9._-]{1,128}\Z")


def _sd_notify(state: str) -> None:
    """Best-effort systemd notify (READY/WATCHDOG); no-op outside systemd."""
    address = os.environ.get("NOTIFY_SOCKET", "")
    if not address:
        return
    try:
        target = "\0" + address[1:] if address.startswith("@") else address
        with socket.socket(socket.AF_UNIX, socket.SOCK_DGRAM) as sock:
            sock.sendto(state.encode(), target)
    except OSError:
        pass

class LinkError(RuntimeError):
    """A link failure whose ``code`` is fixed and content-free."""

    def __init__(self, code: str) -> None:
        super().__init__(code)
        self.code = code


class DeviceTransport(NoiseTransport):
    """Noise XX transport with bearer auth and device-link framing."""

    def __init__(
        self,
        *,
        socket_factory: Any = None,
        noise_factory: Any = None,
        timeout: float = 10.0,
    ) -> None:
        super().__init__()
        self._socket_factory = socket_factory
        self._noise_factory = noise_factory if noise_factory is not None else (
            lambda: _new_initiator(os.urandom(32))
        )
        self.timeout = timeout
        self._assembler = FrameAssembler()
        self._frame_send_lock = asyncio.Lock()
        self._frame_recv_lock = asyncio.Lock()

    @staticmethod
    def _send_raw(session: Any, data: bytes, timeout: float | None) -> None:
        """curl_cffi wants a timeout kwarg; simple injected fakes may not."""
        if type(session).__module__.startswith("curl_cffi"):
            session.send_bytes(data, timeout=timeout)
        else:
            session.send_bytes(data)

    @staticmethod
    def _recv_raw(session: Any, timeout: float | None) -> tuple[bytes, int]:
        if type(session).__module__.startswith("curl_cffi"):
            from curl_cffi.requests import WebSocketTimeout  # noqa: PLC0415

            try:
                return session.recv(timeout=timeout)
            except WebSocketTimeout:
                # Not a TimeoutError subclass: map it so the link sees an idle read.
                raise TimeoutError() from None
        return session.recv()

    async def ping(self) -> None:
        """Send a websocket PING so an idle link stays open (no payload)."""
        if self._session is None:
            raise LinkError("not_connected")
        async with self._frame_send_lock:
            await asyncio.to_thread(self._session.ping, timeout=self.timeout)

    async def _open_socket(self, url: str, headers: dict[str, str]) -> Any:
        if self._socket_factory is not None:
            session = self._socket_factory(url, headers)
            if inspect.isawaitable(session):
                session = await session
            return session
        from curl_cffi.requests import WebSocket  # noqa: PLC0415 - optional dependency

        session = WebSocket()
        try:
            await asyncio.to_thread(
                session.connect,
                url,
                impersonate="chrome",
                timeout=self.timeout,
                verify=True,
                headers=headers,
            )
        except Exception:
            await asyncio.to_thread(session.close)
            raise
        return session

    async def connect(self, vm_id: str, vm_auth_token: str) -> DeviceTransport:
        """Open the websocket and complete a Noise XX handshake."""
        if not isinstance(vm_id, str) or not _SAFE_VM_ID.match(vm_id):
            raise LinkError("invalid_credentials")
        if (
            not isinstance(vm_auth_token, str)
            or not 1 <= len(vm_auth_token) <= 4096
            or any(ord(char) < 32 or ord(char) == 127 for char in vm_auth_token)
        ):
            raise LinkError("invalid_credentials")
        url = GATEWAY_WS_URL + "?vm_id=" + urllib.parse.quote(vm_id, safe="")
        headers = {"Authorization": "Bearer " + vm_auth_token}
        session: Any = None
        try:
            session = await self._open_socket(url, headers)
            noise = self._noise_factory()
            await asyncio.to_thread(
                self._send_raw, session, bytes(noise.write_message(b"")), self.timeout
            )
            data, _flags = await asyncio.to_thread(self._recv_raw, session, self.timeout)
            noise.read_message(bytes(data))
            await asyncio.to_thread(
                self._send_raw, session, bytes(noise.write_message(b"")), self.timeout
            )
            if not noise.handshake_finished:
                raise LinkError("handshake_failed")
        except (LinkError, asyncio.CancelledError):
            if session is not None:
                await asyncio.to_thread(session.close)
            raise
        except Exception as exc:  # noqa: BLE001 - errors may quote the bearer token
            if session is not None:
                await asyncio.to_thread(session.close)
            log.warning("device link handshake failed: %s", type(exc).__name__)
            raise LinkError("connection_failed") from None
        self._session = session
        self._noise = noise
        self._assembler.clear()
        return self

    async def send_frames(self, frames: list[bytes]) -> None:
        """Encrypt and send one or more transport frames, in order."""
        if self._session is None or self._noise is None:
            raise LinkError("not_connected")
        async with self._frame_send_lock:
            for plaintext in frames:
                ciphertext = bytes(self._noise.encrypt(bytes(plaintext)))
                await asyncio.to_thread(self._send_raw, self._session, ciphertext, self.timeout)

    async def recv_frame(self, timeout: float | None = None) -> dict[str, Any] | None:
        """Receive, decrypt and decode one service frame (``None`` if partial)."""
        if self._session is None or self._noise is None:
            raise LinkError("not_connected")
        async with self._frame_recv_lock:
            data, _flags = await asyncio.to_thread(
                self._recv_raw, self._session, self.timeout if timeout is None else timeout
            )
            plaintext = bytes(self._noise.decrypt(bytes(data)))
            record = self._assembler.feed(plaintext)
            if record is None:
                return None
            service, frame = decode_service(record)
            decoded = decode_service_frame(frame)
            decoded["service"] = service
            return decoded

    async def close(self) -> None:
        session = self._session
        self._session = None
        self._noise = None
        self._assembler.clear()
        if session is None:
            return
        try:
            await asyncio.to_thread(session.close)
        except Exception as exc:  # noqa: BLE001 - best effort on shutdown
            log.debug("device link close failed: %s", type(exc).__name__)


class DeviceLink:
    """Client for the Muse ``link.register`` / ``link.invoke`` control stream."""

    def __init__(
        self,
        vm: dict[str, str],
        node_id: str,
        *,
        display_name: str = "muse-cli-bridge CLI",
        platform_name: str | None = None,
        commands: dict[str, dict[str, Any]] | None = None,
        tools: DeviceTools | None = None,
        transport: DeviceTransport | None = None,
        event_log: Any = None,
        workspace: Any = None,
        max_concurrency: int = 8,
        max_queue: int = MAX_QUEUE,
        watchdog_s: float = 15.0,
        register_timeout_s: float = 15.0,
        read_timeout_s: float = 90.0,
        keepalive_s: float = 15.0,
        reconnect_backoff: tuple[float, ...] = (0.5, 1.0, 2.0, 4.0, 8.0, 15.0), 
        backoff_reset_s: float = 10.0,
        once: bool = False,
        dedupe_path: Path | str | None = None,
        journal: DedupeJournal | None = None,
        on_connection_failed: Callable[[], Any] | None = None,
    ) -> None:
        if not isinstance(node_id, str) or not 1 <= len(node_id) <= 128:
            raise LinkError("invalid_node_id")
        self.vm = {
            "vm_id": str(vm.get("vm_id", "")),
            "vm_auth_token": str(vm.get("vm_auth_token", "")),
        }
        self.node_id = node_id
        self.display_name = display_name if isinstance(display_name, str) else "muse-cli-bridge CLI"
        self.platform_name = platform_name or DEVICE_PLATFORM
        self.commands = commands if commands is not None else DEFAULT_COMMANDS
        self._workspace_arg = workspace
        self.tools = tools if tools is not None else DeviceTools(workspace, event_log=event_log)
        self.transport = transport if transport is not None else DeviceTransport()
        self.max_concurrency = max(1, int(max_concurrency))
        self.max_queue = max(0, int(max_queue))
        self.watchdog_s = max(1.0, float(watchdog_s))
        self.register_timeout_s = max(1.0, float(register_timeout_s))
        self.read_timeout_s = max(1.0, float(read_timeout_s))
        # Idle reads after registration send a ping instead of disconnecting.
        self.keepalive_s = max(1.0, float(keepalive_s))
        self.reconnect_backoff = tuple(reconnect_backoff) or (1.0,)
        # A registration that drops immediately is not a healthy connection:
        # backoff only resets after a session stayed up for this long.
        self.backoff_reset_s = max(0.0, float(backoff_reset_s))
        self._backoff_index = 0
        self._closed = False
        self.once = bool(once)
        # Injected by the CLI/TUI so tests stay offline. It is called at most
        # once per outage and may return a fresh vm credential pair.
        self._on_connection_failed = on_connection_failed
        self._refresh_attempted = False

        self._decoder = ControlMessageDecoder()
        self._control_stream_id = 1
        self._register_id = ""
        self._registered = asyncio.Event()
        self._registered_at = 0.0
        self._inflight: dict[str, asyncio.Task[Any]] = {}
        # Always-on inbox: bounded FIFO queue instead of dropping to busy
        # when all execution slots are taken; deduped by invoke id.
        self._queue: deque[tuple[str, str, dict[str, Any], float]] = deque()
        self._queued_ids: set[str] = set()
        # Always-on outbox: completed results not yet acked by a successful
        # send; flushed after every (re)registration. In-memory, bounded.
        self._pending: OrderedDict[str, dict[str, Any]] = OrderedDict()
        self._waiters: set[asyncio.Task[Any]] = set()
        self._completed: OrderedDict[str, dict[str, Any]] = OrderedDict()
        self._seen: OrderedDict[str, None] = OrderedDict()
        self._sent: OrderedDict[str, None] = OrderedDict()
        self._send_locks: OrderedDict[str, asyncio.Lock] = OrderedDict()
        # A path must be passed explicitly; tests stay fully offline.
        self.journal = journal if journal is not None else (
            DedupeJournal(dedupe_path) if dedupe_path is not None else None
        )

    # -- control stream ------------------------------------------------------

    async def _send_control(self, message: dict[str, Any]) -> None:
        body = encode_control_message(message)
        frame = body_chunk_frame(self._control_stream_id, body, end_body=False)
        await self.transport.send_frames(
            encode_service(0, frame, chunk_id=new_chunk_id())
        )

    def _register_workspace(self) -> tuple[str, list[str]]:
        """Advertise the PRIMARY root only; no secrets, no extra disclosures.

        The live tool instance is authoritative: the daemon may have been
        started with explicit ``--workspace`` flags or have reloaded its roots
        from config. ``workspace_snapshot()`` reads the primary and allowlist
        under one lock so a concurrent reload cannot pair a stale primary with
        new roots. The redundant ``workspaces`` list is returned only for a
        single-root device; a multi-root allowlist stays private by default.
        A host with an injected stub simply advertises nothing.
        """
        tools = self.tools
        snapshot = getattr(tools, "workspace_snapshot", None)
        if callable(snapshot):
            try:
                primary, roots = snapshot()
            except Exception:  # noqa: BLE001 - a snapshot failure fails closed
                log.warning("workspace snapshot failed")
                return "", []
            if not isinstance(roots, (tuple, list)):
                roots = ()
        else:
            # Offline stubs: keep the legacy unlocked fallback, never a real
            # DeviceTools (which always provides workspace_snapshot()).
            primary = getattr(tools, "workspace", None)
            roots = getattr(tools, "allowed_roots", None)
        root_values: list[str] = []
        if roots is not None:
            try:
                root_values = [str(root) for root in roots]
            except TypeError:
                root_values = []
        if isinstance(primary, (str, Path)):
            text = str(primary)
        elif root_values:
            text = root_values[0]
        elif isinstance(self._workspace_arg, (str, Path)):
            text = str(self._workspace_arg)
        else:
            text = ""
        workspaces = root_values[:1] if len(root_values) == 1 else []
        return text, workspaces

    async def _open_control(self) -> None:
        self._control_stream_id = 1
        self._register_id = str(uuid.uuid4())
        request = application_request(
            self._control_stream_id, "POST", CONTROL_PATH, end_body=False
        )
        await self.transport.send_frames(encode_service(0, request, chunk_id=new_chunk_id()))
        workspace, workspaces = self._register_workspace()
        params: dict[str, Any] = {
            "workspace": workspace,
            "node_id": self.node_id,
            "display_name": self.display_name,
            "platform": self.platform_name,
            "version": DEVICE_VERSION,
            "device_family": DEVICE_FAMILY,
            "model_id": DEVICE_MODEL,
            "is_wakeup_supported": False,
            "commands_v2": self.commands,
        }
        # Only a single-root device exposes the redundant list; never disclose
        # the full allowlist of a multi-root daemon in link.register.
        if workspaces:
            params["workspaces"] = workspaces
        register = {
            "type": "req",
            "id": self._register_id,
            "method": "link.register",
            "params": params,
        }
        await self._send_control(register)

    def _handle_control_message(self, message: dict[str, Any]) -> None:
        if message.get("id") == self._register_id and message.get("method") is None:
            if message.get("error") or message.get("ok") is False or message.get("status") == "err":
                raise LinkError("registration_failed")
            self._registered_at = time.monotonic()
            self._registered.set()
            log.info("device link registered")
            _sd_notify("READY=1")
            return
        if message.get("event") in {"link.unpaired", "node.unpaired"}:
            raise LinkError("device_unpaired")
        if message.get("method") == "link.invoke" and self._registered.is_set():
            self._dispatch_invoke(message)

    async def _read_one(self, timeout: float | None = None) -> None:
        try:
            frame = await self.transport.recv_frame(
                timeout=self.read_timeout_s if timeout is None else timeout
            )
        except TimeoutError:
            raise LinkError("connection_timeout") from None
        except FrameError:
            raise LinkError("protocol_error") from None
        if frame is None:
            return
        if frame.get("id") != self._control_stream_id:
            return  # this client opens no other streams
        if frame.get("type") == "reset":
            raise LinkError("protocol_error")
        if frame.get("type") == "response":
            status = int(frame.get("status", 0))
            if not 200 <= status < 300:
                raise LinkError("connection_failed")
        body = frame.get("body")
        if isinstance(body, bytes) and body:
            try:
                messages = self._decoder.feed(body)
            except FrameError:
                raise LinkError("protocol_error") from None
            for message in messages:
                self._handle_control_message(message)
        if frame.get("end"):
            raise LinkError("connection_closed")

    # -- invoke dispatch -----------------------------------------------------

    @staticmethod
    def _error(code: str) -> dict[str, Any]:
        return {"ok": False, "error": code}

    async def _send_result_once(self, invoke_id: str, result: dict[str, Any]) -> bool:
        if invoke_id in self._sent:
            self._pending.pop(invoke_id, None)
            return True
        lock = self._send_locks.get(invoke_id)
        if lock is None:
            lock = asyncio.Lock()
            self._send_locks[invoke_id] = lock
        self._send_locks.move_to_end(invoke_id)
        async with lock:
            if invoke_id in self._sent:
                self._pending.pop(invoke_id, None)
                return True
            message = {"method": "link.result", "id": invoke_id, **result}
            try:
                # A wedged socket must not pin this invoke (or its lock) forever.
                async with asyncio.timeout(self.watchdog_s):
                    await self._send_control(message)
            except FrameError as exc:
                # Oversized *and* unserializable results are replaced by the
                # same content-free code; a tool payload is never logged.
                if exc.code not in {"outbound_too_large", "outbound_invalid"}:
                    raise
                fallback = {
                    "method": "link.result",
                    "id": invoke_id,
                    **self._error("result_too_large"),
                }
                async with asyncio.timeout(self.watchdog_s):
                    await self._send_control(fallback)
            self._sent[invoke_id] = None
            self._sent.move_to_end(invoke_id)
            while len(self._sent) > MAX_SEEN:
                self._sent.popitem(last=False)
            # The lock is no longer needed once the result is marked sent;
            # keeping one per unique id would grow without bound.
            self._pending.pop(invoke_id, None)
            self._send_locks.pop(invoke_id, None)
            while len(self._send_locks) > MAX_SEEN:
                self._send_locks.popitem(last=False)
            return True

    def _enqueue_pending(self, invoke_id: str, result: dict[str, Any]) -> None:
        self._pending[invoke_id] = result
        self._pending.move_to_end(invoke_id)
        while len(self._pending) > MAX_COMPLETED:
            self._pending.popitem(last=False)

    async def _flush_outbox(self) -> None:
        """Retry unsent results after (re)registration; stop at first failure."""
        for invoke_id, result in list(self._pending.items()):
            try:
                sent = await self._send_result_once(invoke_id, result)
            except Exception:  # noqa: BLE001 - retry on next registration
                log.warning("device outbox flush failed")
                return
            if not sent:
                return

    def _pump_queue(self) -> None:
        while self._queue and len(self._inflight) < self.max_concurrency and not self._closed:
            invoke_id, command, params, timeout_s = self._queue.popleft()
            self._queued_ids.discard(invoke_id)
            task = asyncio.create_task(self._run_invoke(invoke_id, command, params, timeout_s))
            self._inflight[invoke_id] = task

    def _remember(self, invoke_id: str, result: dict[str, Any]) -> None:
        self._completed[invoke_id] = result
        self._completed.move_to_end(invoke_id)
        while len(self._completed) > MAX_COMPLETED:
            self._completed.popitem(last=False)
        self._seen[invoke_id] = None
        self._seen.move_to_end(invoke_id)
        while len(self._seen) > MAX_SEEN:
            self._seen.popitem(last=False)

    @staticmethod
    async def _result_of(task: asyncio.Task[Any]) -> dict[str, Any]:
        try:
            value = await task
        except asyncio.CancelledError:
            raise
        except Exception:  # noqa: BLE001 - a tool failure is a structured result
            return DeviceLink._error("command_failed")
        return value if isinstance(value, dict) else DeviceLink._error("command_failed")

    async def _run_invoke(
        self,
        invoke_id: str,
        command: str,
        params: dict[str, Any],
        timeout_s: float,
    ) -> None:
        async def execute() -> dict[str, Any]:
            try:
                value = await self.tools.dispatch(command, params, invoke_id=invoke_id)
            except Exception as exc:  # noqa: BLE001 - never surface a tool exception
                log.error("device invoke failed: %s", type(exc).__name__)
                return self._error("command_failed")
            if isinstance(value, dict) and value.get("ok") is True:
                payload = value.get("payload")
                return {"ok": True, "payload": payload if isinstance(payload, dict) else {}}
            error = value.get("error") if isinstance(value, dict) else None
            return self._error(safe_error_code(error))

        try:
            try:
                async with asyncio.timeout(timeout_s + self.watchdog_s):
                    result = await execute()
            except TimeoutError:
                result = self._error("invoke_timeout")
            self._remember(invoke_id, result)
            self._enqueue_pending(invoke_id, result)
            try:
                await self._send_result_once(invoke_id, result)
            except Exception:  # noqa: BLE001 - stays in outbox for next registration
                log.warning("device result send failed")
            if command in MUTATING_COMMANDS and self.journal is not None:
                with suppress(OSError):
                    self.journal.add(invoke_id)
        finally:
            # Cancellation must not pin an id in _inflight forever.
            self._inflight.pop(invoke_id, None)
            self._pump_queue()

    def _dispatch_invoke(self, message: dict[str, Any]) -> None:
        if self._closed:
            return
        raw_id = message.get("id")
        invoke_id = "" if raw_id is None else str(raw_id)
        if not invoke_id or len(invoke_id) > MAX_INVOKE_ID:
            return
        if invoke_id in self._completed:
            result = self._completed[invoke_id]
        elif invoke_id in self._seen or (
            self.journal is not None and self.journal.seen(invoke_id)
        ):
            result = self._error("already_completed")
        else:
            prior = self._inflight.get(invoke_id)
            if prior is not None:
                self._attach(invoke_id, prior)
                return
            if invoke_id in self._queued_ids:
                return  # already in inbox; one result will be sent
            if len(self._inflight) >= self.max_concurrency and len(self._queue) >= self.max_queue:
                result = self._error("busy")
            else:
                command = message.get("command")
                command = command if isinstance(command, str) else ""
                params = message.get("params") if isinstance(message.get("params"), dict) else {}
                raw_timeout = message.get("timeout_ms")
                if (
                    isinstance(raw_timeout, (int, float))
                    and not isinstance(raw_timeout, bool)
                    and raw_timeout > 0
                ):
                    timeout_s = min(MAX_TIMEOUT_S, float(raw_timeout) / 1000.0)
                else:
                    timeout_s = DEFAULT_TIMEOUT_S
                self._seen[invoke_id] = None
                self._seen.move_to_end(invoke_id)
                while len(self._seen) > MAX_SEEN:
                    self._seen.popitem(last=False)
                if len(self._inflight) >= self.max_concurrency:
                    activity = getattr(self.tools, "activity", None)
                    if activity is not None:
                        activity.record(invoke_id, "queued", command=command)
                    self._queue.append((invoke_id, command, params, timeout_s))
                    self._queued_ids.add(invoke_id)
                    return
                task = asyncio.create_task(
                    self._run_invoke(invoke_id, command, params, timeout_s)
                )
                self._inflight[invoke_id] = task
                return
        # An already-known id is answered from cache/busy; keep it async so the
        # control stream never blocks on a slow send.
        self._spawn_send(invoke_id, result)

    def _attach(self, invoke_id: str, prior: asyncio.Task[Any]) -> None:
        async def waiter() -> None:
            result = await self._result_of(prior)
            try:
                await self._send_result_once(invoke_id, result)
            except Exception:  # noqa: BLE001 - the original sender owns the result
                log.debug("duplicate invoke waiter failed")

        self._spawn_send(invoke_id, None, waiter())

    def _spawn_send(
        self, invoke_id: str, result: dict[str, Any] | None, custom: Any = None
    ) -> None:
        if custom is None:
            async def send() -> None:
                try:
                    await self._send_result_once(invoke_id, result or self._error("command_failed"))
                except Exception:  # noqa: BLE001 - never crash the control loop
                    log.debug("cached result send failed")

            custom = send()
        task = asyncio.create_task(custom)
        self._waiters.add(task)
        task.add_done_callback(self._waiters.discard)

    # -- lifecycle -----------------------------------------------------------

    async def _refresh_after_failure(self) -> None:
        """Let the owner renew stale credentials once, before reconnecting.

        The callback is injected; by default nothing happens. Its result is
        accepted only when it is a well-formed vm pair, so a failed refresh
        leaves the previous credentials in place. Only fixed log codes are
        used: a callback exception may quote a token value.
        """
        callback = self._on_connection_failed
        if callback is None:
            return
        try:
            result = callback()
            if inspect.isawaitable(result):
                result = await result
        except Exception:  # noqa: BLE001 - never log a credential-bearing error
            log.warning("device credential refresh failed")
            return
        if result is None:
            return
        if not isinstance(result, dict):
            log.warning("device credential refresh rejected")
            return
        vm_id = str(result.get("vm_id", ""))
        token = str(result.get("vm_auth_token", ""))
        if (
            not _SAFE_VM_ID.match(vm_id)
            or not 1 <= len(token) <= 4096
            or any(ord(char) < 32 or ord(char) == 127 for char in token)
        ):
            log.warning("device credential refresh rejected")
            return
        self.vm = {"vm_id": vm_id, "vm_auth_token": token}
        log.info("device credentials refreshed")

    async def connect_once(self) -> None:
        await self.transport.connect(self.vm["vm_id"], self.vm["vm_auth_token"])
        self._decoder.clear()
        self._registered.clear()
        self._registered_at = 0.0
        await self._open_control()
        async with asyncio.timeout(self.register_timeout_s):
            while not self._registered.is_set():
                await self._read_one()
        await self._flush_outbox()
        await self._serve()

    async def _serve(self) -> None:
        while True:
            try:
                await self._read_one(timeout=self.keepalive_s)
            except LinkError as exc:
                if exc.code != "connection_timeout":
                    raise
                # An idle gateway is normal: ping instead of tearing the link down.
                await self._keepalive()

    async def _keepalive(self) -> None:
        # shortcut: pongs are consumed inside curl_cffi, so a silently dead peer
        # is only detected when the ping write fails (TCP retransmit timeout);
        # upgrade when the transport exposes pong receipt.
        ping = getattr(self.transport, "ping", None)
        if ping is None:
            raise LinkError("connection_timeout")
        try:
            async with asyncio.timeout(self.watchdog_s):
                await ping()
        except asyncio.CancelledError:
            raise
        except Exception:  # noqa: BLE001 - a failed ping means a dead link
            raise LinkError("connection_timeout") from None

    async def run(self) -> None:
        """Serve invokes forever, reconnecting with bounded exponential backoff."""
        async def heartbeat() -> None:
            while True:
                _sd_notify("WATCHDOG=1")
                await asyncio.sleep(10.0)
        beat = asyncio.create_task(heartbeat())
        try:
            await self._run_loop()
        finally:
            beat.cancel()

    async def _run_loop(self) -> None:
        while True:
            registered = False
            failure_code = ""
            try:
                log.info("device link connecting")
                await self.connect_once()
            except asyncio.CancelledError:
                raise
            except (LinkError, TimeoutError) as exc:
                failure_code = exc.code if isinstance(exc, LinkError) else "connection_timeout"
                log.warning("device link disconnected: %s", failure_code)
            except Exception as exc:  # noqa: BLE001 - never leak an exception value
                log.warning("device link disconnected: %s", type(exc).__name__)
            finally:
                registered = self._registered.is_set()
                try:
                    await self.transport.close()
                except Exception:  # noqa: BLE001 - a broken close must not kill run()
                    log.debug("device link close failed")
                self._registered.clear()
                self._decoder.clear()
                # _sent and _send_locks persist: a result marked sent was
                # delivered, and one that failed stays retryable from the
                # completed/journal dedupe caches on the next connection.
            # Measure from registration, not from handshake start.
            stable = registered and time.monotonic() - self._registered_at >= self.backoff_reset_s
            if stable:
                self._backoff_index = 0
            # Refresh tokens are single use: one attempt per outage. Any
            # successful registration re-arms it for a later expiry.
            if registered:
                self._refresh_attempted = False
            elif failure_code == "connection_failed" and not self._refresh_attempted:
                self._refresh_attempted = True
                await self._refresh_after_failure()
            if self.once:
                return
            base_delay = self.reconnect_backoff[
                min(self._backoff_index, len(self.reconnect_backoff) - 1)
            ]
            # Full jitter: avoids synchronized reconnect storms after a
            # gateway-wide drop, and returns faster on average.
            delay = random.uniform(0.0, base_delay)
            self._backoff_index += 1
            log.info("device link reconnect scheduled in %.2fs", delay)
            await asyncio.sleep(delay)

    async def close(self) -> None:
        if self._closed:
            return
        self._closed = True
        # The CLI runs run() and close() in separate event loops; only touch
        # tasks that still belong to this one.
        loop = asyncio.get_running_loop()
        tasks = [
            task
            for task in (*self._inflight.values(), *self._waiters)
            if not task.done() and task.get_loop() is loop
        ]
        self._inflight.clear()
        self._queue.clear()
        self._queued_ids.clear()
        self._waiters.clear()
        for task in tasks:
            task.cancel()
        if tasks:
            try:
                async with asyncio.timeout(self.watchdog_s):
                    await asyncio.gather(*tasks, return_exceptions=True)
            except TimeoutError:
                log.debug("device link invoke shutdown timed out")
        try:
            try:
                await self.transport.close()
            except Exception:  # noqa: BLE001 - best effort on shutdown
                log.debug("device link close failed")
        finally:
            await self.tools.close()


__all__ = ["DEVICE_PLATFORM", "DeviceLink", "DeviceTransport", "LinkError"]
