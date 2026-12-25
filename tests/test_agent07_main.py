"""Offline lifecycle regressions for the embedded daemon in ``python -m``.

All collaborators are fakes: no device, network, subprocess or real signal is
used. The scenarios cover a TUI that disappears mid-protocol (broken stdout),
a stop signal, a device task that ignores cancellation, and every lock-release
path. Exception values used here carry a marker that must never reach a log.
"""

from __future__ import annotations

import asyncio
import logging
import os
import signal
import sys
from types import SimpleNamespace
from typing import Any

import muse_cli_bridge.__main__ as bridge_main
import pytest

SECRET = "TOKEN_LIFECYCLE_SECRET_9182"


class FakeLock:
    """Lock seam: records acquisition and every release."""

    def __init__(self) -> None:
        self.acquired = False
        self.releases: list[int] = []

    def acquire(self) -> bool:
        self.acquired = True
        return True

    def release(self) -> None:
        self.releases.append(1)


class FakeLink:
    """Device-link seam with optional failures and a stubborn cancel path."""

    def __init__(
        self,
        *,
        ignore_first_cancel: bool = False,
        close_error: BaseException | None = None,
    ) -> None:
        self.started = asyncio.Event()
        self.ignore_first_cancel = ignore_first_cancel
        self.close_error = close_error
        self.closed = 0
        self.tools = object()

    async def run(self) -> None:
        self.started.set()
        try:
            await asyncio.Event().wait()
        except asyncio.CancelledError:
            if not self.ignore_first_cancel:
                raise
            # A cancel-resistant transport must not hold the child open.
            await asyncio.Event().wait()

    async def close(self) -> None:
        self.closed += 1
        if self.close_error is not None:
            raise self.close_error


class FakeBridge:
    """Protocol-loop seam: either raises immediately or waits for cancellation."""

    def __init__(self, *, error: BaseException | None = None, wait: bool = False) -> None:
        self.error = error
        self.wait = wait
        self.started = asyncio.Event()
        self.attached: list[Any] = []
        self.shutdown = False

    def attach_device_tools(self, tools: Any) -> None:
        self.attached.append(tools)

    async def run(self) -> None:
        self.started.set()
        if self.error is not None:
            raise self.error
        if self.wait:
            await asyncio.Event().wait()


def _patch_enrolled(monkeypatch: pytest.MonkeyPatch, lock: FakeLock, link: Any) -> None:
    """Make ``_prepare_device`` see an enrolled device with fake collaborators."""

    class LockClass:
        def __init__(self, *, node_id: str = "") -> None:
            assert node_id == "node-1"
            lock.acquire()

        def acquire(self) -> bool:
            return True

        def release(self) -> None:
            lock.release()

    monkeypatch.setattr(
        "muse_cli_bridge.device.auth.DeviceAuth.status",
        lambda self: {"enrolled": True},
        raising=False,
    )
    monkeypatch.setattr(
        "muse_cli_bridge.device.auth.DeviceAuth.node_id",
        lambda self: "node-1",
        raising=False,
    )
    monkeypatch.setattr("muse_cli_bridge.device.lock.DeviceDaemonLock", LockClass)
    monkeypatch.setattr(bridge_main, "_refresh_device_credentials", lambda: None)
    monkeypatch.setattr(bridge_main, "_device_link_factory", lambda *a, **k: link)


# --- broken pipe / EOF --------------------------------------------------------


def test_broken_pipe_closes_device_then_releases_lock(caplog: pytest.LogCaptureFixture) -> None:
    link = FakeLink()
    lock = FakeLock()
    bridge = FakeBridge(error=BrokenPipeError(SECRET))

    with caplog.at_level(logging.DEBUG):
        with pytest.raises(BrokenPipeError):
            asyncio.run(bridge_main._serve(bridge, (link, lock)))

    assert link.closed == 1
    assert lock.releases == [1]
    assert SECRET not in caplog.text
    assert "BrokenPipeError" not in caplog.text


def test_device_exception_never_reaches_the_log(caplog: pytest.LogCaptureFixture) -> None:
    class Boom:
        async def run(self) -> None:
            raise RuntimeError(SECRET)

    with caplog.at_level(logging.DEBUG):
        asyncio.run(bridge_main._device_runner(Boom()))

    assert bridge_main.DEVICE_STOPPED in caplog.text
    assert SECRET not in caplog.text
    assert "RuntimeError" not in caplog.text


# --- signals and bounded shutdown ---------------------------------------------


def test_stop_signal_ends_bridge_and_releases_lock(monkeypatch: pytest.MonkeyPatch) -> None:
    captured: dict[str, asyncio.Event] = {}
    unblocked: list[int] = []

    def install(_loop: Any, stop: asyncio.Event) -> dict[int, Any]:
        captured["stop"] = stop
        return {}  # do not touch the pytest process's signal dispositions

    monkeypatch.setattr(bridge_main, "_install_stop_handlers", install)
    monkeypatch.setattr(bridge_main, "_unblock_stdin", lambda: unblocked.append(1))
    link = FakeLink()
    lock = FakeLock()
    bridge = FakeBridge(wait=True)

    async def scenario() -> None:
        task = asyncio.create_task(bridge_main._serve(bridge, (link, lock)))
        await asyncio.wait_for(link.started.wait(), timeout=1)
        await asyncio.wait_for(bridge.started.wait(), timeout=1)
        captured["stop"].set()  # the signal handler's callback
        await asyncio.wait_for(task, timeout=1)

    asyncio.run(scenario())

    assert unblocked == [1]
    assert link.closed == 1
    assert lock.releases == [1]


def test_cancel_resistant_device_does_not_hold_shutdown(
    monkeypatch: pytest.MonkeyPatch, caplog: pytest.LogCaptureFixture
) -> None:
    monkeypatch.setattr(bridge_main, "_SHUTDOWN_TIMEOUT", 0.05)
    monkeypatch.setattr(bridge_main, "_install_stop_handlers", lambda *_a: {})
    link = FakeLink(ignore_first_cancel=True, close_error=RuntimeError(SECRET))
    lock = FakeLock()
    bridge = FakeBridge(error=BrokenPipeError(SECRET))

    with caplog.at_level(logging.DEBUG):
        with pytest.raises(BrokenPipeError):
            asyncio.run(bridge_main._serve(bridge, (link, lock)))

    assert lock.releases == [1]
    assert SECRET not in caplog.text


def test_stop_handlers_are_installed_and_restored(monkeypatch: pytest.MonkeyPatch) -> None:
    callbacks: dict[int, Any] = {}
    removed: list[int] = []

    class FakeLoop:
        def add_signal_handler(self, sig: int, callback: Any) -> None:
            callbacks[sig] = callback

        def remove_signal_handler(self, sig: int) -> None:
            removed.append(sig)
            callbacks.pop(sig, None)

    stop = asyncio.Event()
    installed = bridge_main._install_stop_handlers(FakeLoop(), stop)
    assert set(installed) == set(bridge_main._STOP_SIGNALS)
    assert signal.SIGINT in callbacks and signal.SIGTERM in callbacks

    callbacks[signal.SIGTERM]()
    assert stop.is_set()

    bridge_main._restore_stop_handlers(FakeLoop(), installed)
    assert not callbacks
    assert set(removed) == set(installed)


def test_stop_handlers_fall_back_to_signal_signal(monkeypatch: pytest.MonkeyPatch) -> None:
    captured: dict[int, Any] = {}

    class FakeLoop:
        def add_signal_handler(self, *_args: Any, **_kwargs: Any) -> None:
            raise NotImplementedError

        def remove_signal_handler(self, *_args: Any, **_kwargs: Any) -> None:
            pass

        @staticmethod
        def call_soon_threadsafe(callback: Any, *args: Any) -> None:
            callback(*args)

    monkeypatch.setattr(signal, "signal", lambda sig, handler: captured.setdefault(sig, handler))
    stop = asyncio.Event()
    installed = bridge_main._install_stop_handlers(FakeLoop(), stop)

    assert signal.SIGTERM in captured
    captured[signal.SIGTERM](signal.SIGTERM, None)
    assert stop.is_set()
    bridge_main._restore_stop_handlers(FakeLoop(), installed)


# --- lock ownership on prepare paths ------------------------------------------


def test_prepare_device_releases_lock_when_tui_binding_fails(
    monkeypatch: pytest.MonkeyPatch, caplog: pytest.LogCaptureFixture
) -> None:
    lock = FakeLock()
    link = FakeLink()
    _patch_enrolled(monkeypatch, lock, link)

    class BadBridge:
        def attach_device_tools(self, _tools: Any) -> None:
            raise RuntimeError(SECRET)

    bridge = BadBridge()
    with caplog.at_level(logging.DEBUG):
        assert bridge_main._prepare_device(bridge, None) is None  # type: ignore[arg-type]

    assert lock.acquired is True
    assert lock.releases == [1]
    assert bridge_main.DEVICE_START_FAILED in caplog.text
    assert SECRET not in caplog.text


def test_prepare_device_session_releases_lock_once(monkeypatch: pytest.MonkeyPatch) -> None:
    lock = FakeLock()
    link = FakeLink()
    _patch_enrolled(monkeypatch, lock, link)
    bridge = FakeBridge()

    session = bridge_main._prepare_device(bridge, None)  # type: ignore[arg-type]
    assert isinstance(session, bridge_main._DeviceSession)
    assert session.link is link
    assert bridge.attached == [link.tools]
    assert lock.releases == []

    session.release()
    session.release()
    assert lock.releases == [1]


# --- top-level exit codes and stdout hygiene ----------------------------------


@pytest.mark.parametrize(
    ("error", "expected_code"),
    [(BrokenPipeError(SECRET), 0), (RuntimeError(SECRET), 1), (KeyboardInterrupt(), 130)],
)
def test_main_never_prints_exception_text(
    monkeypatch: pytest.MonkeyPatch,
    caplog: pytest.LogCaptureFixture,
    error: BaseException,
    expected_code: int,
) -> None:
    calls: list[Any] = []
    engines = {"noise": object()}
    monkeypatch.setattr(bridge_main, "_all_engines", lambda: engines)
    monkeypatch.setattr(bridge_main, "_close_engines", lambda given: calls.append(given))
    monkeypatch.setattr(bridge_main, "EventLog", lambda _path: object())
    monkeypatch.setattr(bridge_main, "Workflow", lambda *_a, **_k: object())
    monkeypatch.setattr(
        bridge_main,
        "tui_bridge",
        SimpleNamespace(DEMO=False, TuiBridge=lambda **_k: object()),
    )
    monkeypatch.setattr(bridge_main, "_prepare_device", lambda *_a, **_k: None)
    monkeypatch.setattr(bridge_main, "_silence_broken_stdout", lambda: calls.append("silenced"))

    def serve(*_args: Any, **_kwargs: Any) -> None:
        raise error

    monkeypatch.setattr(bridge_main, "_serve", serve)

    with caplog.at_level(logging.DEBUG):
        assert bridge_main.main([]) == expected_code

    assert engines in calls  # engines are closed on every exit path
    assert ("silenced" in calls) is isinstance(error, BrokenPipeError)
    assert SECRET not in caplog.text
    assert type(error).__name__ not in caplog.text


def test_silence_broken_stdout_redirects_fd(monkeypatch: pytest.MonkeyPatch) -> None:
    dup2_calls: list[tuple[int, int]] = []
    fake_os = SimpleNamespace(
        devnull=os.devnull,
        O_WRONLY=os.O_WRONLY,
        open=lambda _path, _mode: 77,
        dup2=lambda src, dst: dup2_calls.append((src, dst)),
        close=lambda _fd: None,
    )
    monkeypatch.setattr(bridge_main, "os", fake_os)

    class FakeStdout:
        def flush(self) -> None:
            return None

        def fileno(self) -> int:
            return 42

    monkeypatch.setattr(sys, "stdout", FakeStdout())
    bridge_main._silence_broken_stdout()
    assert dup2_calls == [(77, 42)]
