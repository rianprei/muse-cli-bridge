"""Executable bridge for the vendored pro TUI.

``python3 -m muse_cli_bridge`` speaks the JSON-lines protocol implemented by
:class:`muse_cli_bridge.tui_bridge.TuiBridge`. This is the module the pro TUI
spawns: the upstream ``muse-cli.bridge`` is never imported on that path, so the
fail-closed approval gate, the workflow and the local method surface are always
in the shipped process.

When this PC is enrolled as a Muse device, the same process also runs one
``DeviceLink`` as a background asyncio task. The TUI therefore needs no second
command: local approvals surface in its Aprovações panel and the status bar
shows the device link's state. A 0600 pid/node lock keeps a second link with
the same node id from registering twice; a live owner makes this process fail
soft with a fixed log line.

Lifecycle: EOF/``shutdown``/stop signal all converge on one bounded cleanup.
The bridge read, the device runner and the link close are cancelled or awaited
with a deadline, then the lock is released exactly once on *every* exit path —
including a broken stdout pipe when the parent TUI disappears. Only fixed,
content-free messages are logged: an exception value may carry a credential.
"""

from __future__ import annotations

import asyncio
import logging
import os
import signal
import sys
from contextlib import suppress
from pathlib import Path
from typing import Any

from . import tui_bridge
from .cli import (
    _all_engines,
    _close_engines,
    _device_link_factory,
    _refresh_device_credentials,
)
from .workflow import DEFAULT_APPROVAL_PATH, DEFAULT_EVENT_LOG_PATH, EventLog, Workflow

log = logging.getLogger(__name__)

DEVICE_ALREADY_RUNNING = "device daemon already running; skipping"
DEVICE_START_FAILED = "device daemon could not start"
DEVICE_STOPPED = "device daemon stopped"
BRIDGE_STOPPED = "bridge stopped"

# Bounded shutdown: no single cleanup step may hold the child open after the
# TUI has gone away (a dead parent must not leave a registered, locked daemon).
_SHUTDOWN_TIMEOUT = 2.0
_STOP_SIGNALS: tuple[int, ...] = tuple(
    getattr(signal, name) for name in ("SIGINT", "SIGTERM", "SIGHUP") if hasattr(signal, name)
)


def _log_fixed(level: int, message: str) -> None:
    """Emit a content-free line; never format an exception into a message."""
    with suppress(Exception):  # noqa: BLE001 - logging cannot break shutdown
        log.log(level, message)


def _tui_approval_channel(bridge: tui_bridge.TuiBridge, workflow: Workflow):
    """Push pending device approvals to the TUI; decisions come from the panel."""

    async def on_approval(approval_id: str, _command: str) -> None:
        detail = ""
        for item in workflow.pending_approvals():
            if item.get("approval_id") == approval_id:
                detail = str(item.get("detail", ""))
                break
        # The detail is already redacted by DeviceTools and the workflow.
        bridge._push(
            "device.approval",
            {"approval_id": approval_id, "detail": detail, "action": "device"},
        )

    return on_approval


class _DeviceSession:
    """Own the embedded link and its lock; lock release is exactly-once."""

    def __init__(self, link: Any, lock: Any) -> None:
        self.link = link
        self.lock = lock
        self._released = False

    def release(self) -> None:
        if self._released:
            return
        self._released = True
        with suppress(Exception):  # noqa: BLE001 - a lock failure is not fatal
            self.lock.release()


def _prepare_device(
    bridge: tui_bridge.TuiBridge,
    workflow: Workflow,
    *,
    workspace: Path | None = None,
) -> _DeviceSession | None:
    """Start one embedded device link when enrolled; fail soft otherwise."""
    from .device.auth import DeviceAuth
    from .device.lock import DeviceDaemonLock

    auth = DeviceAuth()
    if not auth.status().get("enrolled"):
        return None
    # Device tokens expire; renew best-effort before opening the link. If the
    # renewal fails we keep the saved credentials and let the link fail soft.
    # The helper logs a fixed code only; no token value reaches a log line.
    _refresh_device_credentials()
    try:
        node_id = auth.node_id()
    except Exception:  # noqa: BLE001 - a malformed state file is not fatal
        _log_fixed(logging.INFO, DEVICE_START_FAILED)
        return None

    lock = DeviceDaemonLock(node_id=node_id)
    if not lock.acquire():
        _log_fixed(logging.INFO, DEVICE_ALREADY_RUNNING)
        return None
    # From here on every exit path must drop the lock, including a failure in
    # the link factory or in the TUI's tool binding.
    session = _DeviceSession(None, lock)
    try:
        link = _device_link_factory(
            workspace,
            workflow=workflow,
            on_approval=_tui_approval_channel(bridge, workflow),
        )
        # Bind the live tool instance so TUI workspace add/remove edits take
        # effect in the embedded daemon without a restart.
        bridge.attach_device_tools(link.tools)
    except Exception:  # noqa: BLE001 - never leak a credential-bearing error
        session.release()
        _log_fixed(logging.INFO, DEVICE_START_FAILED)
        return None
    session.link = link
    # The link owns its credentials; no token reaches a log or event.
    return session


async def _device_runner(link: Any) -> None:
    try:
        await link.run()
    except asyncio.CancelledError:
        raise
    except Exception:  # noqa: BLE001 - exception text may carry secret data
        _log_fixed(logging.WARNING, DEVICE_STOPPED)


def _install_stop_handlers(loop: asyncio.AbstractEventLoop, stop: asyncio.Event) -> dict[int, Any]:
    """Route stop signals to *stop*, restoring nothing until cleanup finishes."""
    installed: dict[int, Any] = {}
    for sig in _STOP_SIGNALS:
        try:
            previous = signal.getsignal(sig)
        except (ValueError, OSError):
            continue

        def _handler(_signum, _frame, _loop=loop, _stop=stop) -> None:
            with suppress(Exception):
                _loop.call_soon_threadsafe(_stop.set)

        # The loop handler is preferred (threadsafe and asyncio-native). The
        # plain signal handler covers platforms/threads where it is unavailable.
        try:
            loop.add_signal_handler(sig, stop.set)
            installed[sig] = previous
            continue
        except (NotImplementedError, RuntimeError, ValueError, OSError):
            pass
        try:
            signal.signal(sig, _handler)
            installed[sig] = previous
        except (ValueError, OSError, RuntimeError):
            pass
    return installed


def _restore_stop_handlers(loop: asyncio.AbstractEventLoop, installed: dict[int, Any]) -> None:
    """Put the process's previous signal dispositions back after cleanup."""
    for sig, previous in installed.items():
        with suppress(Exception):  # noqa: BLE001 - never mask the real outcome
            loop.remove_signal_handler(sig)
        with suppress(Exception):  # noqa: BLE001 - non-main thread cannot restore
            signal.signal(sig, previous)


def _unblock_stdin() -> None:
    """Unblock a concurrent ``stdin.readline`` thread during signal shutdown.

    ``TuiBridge.run`` reads stdin in the default executor. Closing the fd makes
    that blocked read fail immediately instead of keeping the loop alive after
    the stop signal; the already-pending bridge task is cancelled as well.
    """
    try:
        fd = sys.stdin.fileno()
    except (AttributeError, OSError, ValueError):
        return
    with suppress(OSError):
        os.close(fd)


def _silence_broken_stdout() -> None:
    """Stop the interpreter's final flush from re-raising a broken pipe."""
    with suppress(Exception):  # noqa: BLE001 - stdout may already be detached
        sys.stdout.flush()
    try:
        fd = sys.stdout.fileno()
    except (AttributeError, OSError, ValueError):
        return
    if fd < 0:
        return
    try:
        devnull = os.open(os.devnull, os.O_WRONLY)
        try:
            os.dup2(devnull, fd)
        finally:
            os.close(devnull)
    except OSError:
        pass


async def _stop_task(task: asyncio.Task[Any] | None) -> None:
    """Cancel one task and await it within a deadline; consume its outcome."""
    if task is None:
        return
    if not task.done():
        task.cancel()
    try:
        # shield(): wait_for's own timeout must not cancel our task twice.
        await asyncio.wait_for(asyncio.shield(task), timeout=_SHUTDOWN_TIMEOUT)
    except asyncio.CancelledError:
        pass
    except Exception:  # noqa: BLE001 - cleanup must never raise exception text
        pass
    if task.done() and not task.cancelled():
        with suppress(Exception):  # noqa: BLE001 - retrieve to avoid "never awaited"
            task.exception()


async def _close_link(link: Any) -> None:
    """Close the device link within a deadline, without surfacing error text."""
    close = getattr(link, "close", None)
    if link is None or not callable(close):
        return
    try:
        await asyncio.wait_for(close(), timeout=_SHUTDOWN_TIMEOUT)
    except asyncio.CancelledError:
        pass
    except Exception:  # noqa: BLE001 - the error may quote a credential
        pass


def _coerce_session(device: _DeviceSession | tuple[Any, Any] | None) -> _DeviceSession | None:
    """Accept the session from main() and the legacy ``(link, lock)`` shape."""
    if device is None:
        return None
    if isinstance(device, _DeviceSession):
        return device
    try:
        link, lock = device
    except (TypeError, ValueError):
        return None
    return _DeviceSession(link, lock)


async def _serve(
    bridge: tui_bridge.TuiBridge,
    device: _DeviceSession | tuple[Any, Any] | None = None,
    *,
    trace: bool = False,
) -> None:
    """Serve lines until EOF, ``shutdown`` or a stop signal, then clean up."""
    session = _coerce_session(device)
    link = session.link if session is not None else None
    if trace:
        engine = bridge._engine
        if engine is not None and hasattr(engine, "start_trace"):
            engine.start_trace(bridge.push_trace)
        bridge.start_local_trace()
    task: asyncio.Task[None] | None = (
        asyncio.create_task(_device_runner(link)) if link is not None else None
    )
    loop = asyncio.get_running_loop()
    stop = asyncio.Event()
    installed = _install_stop_handlers(loop, stop)
    bridge_task: asyncio.Task[None] | None = None
    stop_task: asyncio.Task[bool] | None = None
    bridge_error: BaseException | None = None
    try:
        bridge_task = asyncio.create_task(bridge.run())
        stop_task = asyncio.create_task(stop.wait())
        done, _pending = await asyncio.wait(
            {bridge_task, stop_task}, return_when=asyncio.FIRST_COMPLETED
        )
        if stop_task in done and not bridge_task.done():
            # A signal must end the blocking stdin read, not wait for input.
            with suppress(Exception):  # noqa: BLE001 - a stub bridge may lack it
                bridge._shutdown = True
            _unblock_stdin()
            bridge_task.cancel()
    finally:
        try:
            await _stop_task(bridge_task)
            await _stop_task(task)
            await _close_link(link)
        finally:
            # The lock is the last thing dropped. Even a failing close or a
            # second signal cannot bypass it.
            if session is not None:
                session.release()
            _restore_stop_handlers(loop, installed)
            if stop_task is not None and not stop_task.done():
                stop_task.cancel()
                with suppress(asyncio.CancelledError, Exception):
                    await stop_task
    if bridge_task is not None and bridge_task.done() and not bridge_task.cancelled():
        bridge_error = bridge_task.exception()
    if bridge_error is not None:
        raise bridge_error


def main(argv: list[str] | None = None) -> int:
    """Build the real collaborators, serve JSON lines, clean up every engine."""
    args = list(sys.argv[1:] if argv is None else argv)
    if "--demo" in args:
        tui_bridge.DEMO = True

    engines: dict[str, Any] = {}
    session: _DeviceSession | None = None
    code = 0
    try:
        engines = _all_engines()
        engine = engines.get("noise")
        # The approval path is shared with the embedded device daemon so the
        # TUI sees the very same pending requests and grants.
        log_file = EventLog(DEFAULT_EVENT_LOG_PATH)
        workflow = Workflow(
            engine,
            log_file,
            workdir=Path.cwd(),
            approval_path=DEFAULT_APPROVAL_PATH,
        )
        bridge = tui_bridge.TuiBridge(engine=engine, event_log=log_file, workflow=workflow)
        # Trace tasks need the running loop, so they start inside _serve().
        from .trace_config import trace_enabled

        traced = trace_enabled()
        if not tui_bridge.DEMO:
            session = _prepare_device(bridge, workflow)
        asyncio.run(_serve(bridge, session, trace=traced))
    except BrokenPipeError:
        # The parent TUI closed its pipe. Redirect the fd so the interpreter's
        # final flush cannot print a BrokenPipe traceback to stderr.
        _silence_broken_stdout()
    except KeyboardInterrupt:
        code = 130
    except BaseException:
        _log_fixed(logging.WARNING, BRIDGE_STOPPED)
        code = 1
    finally:
        if session is not None:
            session.release()  # backstop if _serve never took ownership
        # TuiBridge.close() reaps the engine it owns; this also closes any other
        # engine the factory created. Engine close methods are idempotent.
        _close_engines(engines)
    return code


if __name__ == "__main__":
    raise SystemExit(main())
