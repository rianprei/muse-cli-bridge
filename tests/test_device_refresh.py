"""Offline tests for expired device-token recovery (no sockets, no secrets logged)."""

from __future__ import annotations

import asyncio
import json
import logging
from pathlib import Path
from typing import Any

import pytest
from muse_cli_bridge import cli
from muse_cli_bridge.device.auth import DEVICE_ROOT, AuthError, DeviceAuth
from muse_cli_bridge.device.link import DeviceLink, LinkError

REFRESH_URL = DEVICE_ROOT + "/device_token/refresh"
FETCH_URL = DEVICE_ROOT + "/fetch_vms"


class Response:
    def __init__(self, payload: object, status: int = 200) -> None:
        self.status_code = status
        self._payload = payload

    def json(self) -> object:
        return self._payload


class FakeRq:
    """Minimal injectable HTTP client; ``overrides`` may hold an exception."""

    def __init__(self, overrides: dict[tuple[str, str], object] | None = None) -> None:
        self.calls: list[tuple[str, str, dict[str, Any]]] = []
        self.overrides = overrides or {}

    def get(self, url: str, **kwargs: Any) -> Response:
        return self._respond("GET", url, kwargs)

    def post(self, url: str, **kwargs: Any) -> Response:
        return self._respond("POST", url, kwargs)

    def _respond(self, method: str, url: str, kwargs: dict[str, Any]) -> Response:
        self.calls.append((method, url, kwargs))
        handler = self.overrides.get((method, url))
        if isinstance(handler, BaseException):
            raise handler
        if isinstance(handler, Response):
            return handler
        if callable(handler):
            return handler(kwargs)
        return Response({})


def _state(tmp_path: Path, *, refresh: str = "OLD_REFRESH") -> Path:
    path = tmp_path / "device.json"
    path.write_text(
        json.dumps(
            {
                "agent": {
                    "node_id": "homelink-abc123",
                    "sdk_token": "mgst_SECRET_SDK",
                    "device": {
                        "access_token": "OLD_ACCESS",
                        "refresh_token": refresh,
                    },
                    "vm": {"vm_id": "vm-1", "vm_auth_token": "OLD_VM_SECRET"},
                }
            }
        ),
        encoding="utf-8",
    )
    path.chmod(0o600)
    return path


def _ok_rq() -> FakeRq:
    return FakeRq(
        {
            ("POST", REFRESH_URL): Response(
                {"payload": {"access_token": "NEW_ACCESS", "refresh_token": "NEW_REFRESH"}}
            ),
            ("GET", FETCH_URL): Response(
                {
                    "vm_list": [
                        {"vm_id": "vm-other", "vm_auth_token": "OTHER_SECRET"},
                        {"vm_id": "vm-1", "vm_auth_token": "NEW_VM_SECRET"},
                    ]
                }
            ),
        }
    )


def test_refresh_success_exact_contract_and_0600_state(tmp_path, caplog):
    path = _state(tmp_path)
    rq = _ok_rq()
    with caplog.at_level(logging.DEBUG):
        result = DeviceAuth(path, rq=rq).refresh()

    assert result == {
        "status": "refreshed",
        "enrolled": True,
        "message": "device token refreshed",
    }
    assert all(isinstance(value, (str, bool)) for value in result.values())

    assert len(rq.calls) == 2
    method, url, kwargs = rq.calls[0]
    assert (method, url) == ("POST", REFRESH_URL)
    assert kwargs["json"] == {
        "device_id": "homelink-abc123",
        "sdk_token": "mgst_SECRET_SDK",
    }
    assert kwargs["headers"]["Authorization"] == "Bearer hatch_refresh:OLD_REFRESH"
    method, url, kwargs = rq.calls[1]
    assert (method, url) == ("GET", FETCH_URL)
    assert kwargs["headers"]["Authorization"] == "Bearer NEW_ACCESS"

    raw = path.read_text(encoding="utf-8")
    assert path.stat().st_mode & 0o777 == 0o600
    agent = json.loads(raw)["agent"]
    assert agent["device"] == {
        "access_token": "NEW_ACCESS",
        "refresh_token": "NEW_REFRESH",
    }
    assert agent["vm"] == {"vm_id": "vm-1", "vm_auth_token": "NEW_VM_SECRET"}
    assert "OLD_ACCESS" not in raw and "OLD_VM_SECRET" not in raw
    for secret in ("OLD_ACCESS", "OLD_REFRESH", "NEW_ACCESS", "NEW_REFRESH", "NEW_VM_SECRET"):
        assert secret not in caplog.text
    assert "SECRET" not in json.dumps(result)


def test_refresh_failure_keeps_state_and_logs_no_token(tmp_path, caplog):
    path = _state(tmp_path)
    before = path.read_bytes()
    rq = FakeRq(
        {("POST", REFRESH_URL): RuntimeError("OLD_REFRESH appeared in a client error")}
    )
    with caplog.at_level(logging.DEBUG):
        with pytest.raises(AuthError) as exc:
            DeviceAuth(path, rq=rq).refresh()
    assert exc.value.code == "refresh_failed"
    assert "OLD_REFRESH" not in str(exc.value)
    assert path.read_bytes() == before
    assert "OLD_REFRESH" not in caplog.text


def test_fetch_failure_keeps_state(tmp_path, caplog):
    path = _state(tmp_path)
    before = path.read_bytes()
    rq = FakeRq(
        {
            ("POST", REFRESH_URL): Response(
                {"access_token": "NEW_ACCESS", "refresh_token": "NEW_REFRESH"}
            ),
            ("GET", FETCH_URL): Response({"error": "NEW_ACCESS"}, status=503),
        }
    )
    with caplog.at_level(logging.DEBUG):
        with pytest.raises(AuthError) as exc:
            DeviceAuth(path, rq=rq).refresh()
    assert exc.value.code == "fetch_vms_failed"
    assert path.read_bytes() == before
    assert "NEW_ACCESS" not in caplog.text


def test_prefixed_refresh_token_is_not_doubled(tmp_path):
    path = _state(tmp_path, refresh="hatch_refresh:PREFIXED_SECRET")
    rq = _ok_rq()
    DeviceAuth(path, rq=rq).refresh()
    assert rq.calls[0][2]["headers"]["Authorization"] == "Bearer hatch_refresh:PREFIXED_SECRET"


class FailingTransport:
    """Fail every connect with the link's fixed code, never touching a socket."""

    async def connect(self, vm_id: str, token: str) -> None:
        raise LinkError("connection_failed")

    async def send_frames(self, frames: list[bytes]) -> None:
        return None

    async def recv_frame(self, timeout: float | None = None) -> dict[str, Any] | None:
        return None

    async def close(self) -> None:
        return None


class StubTools:
    async def dispatch(self, *args: Any, **kwargs: Any) -> dict[str, Any]:
        return {"ok": True, "payload": {}}

    async def close(self) -> None:
        return None


def test_connection_failed_refreshes_once_before_reconnect(caplog):
    async def scenario() -> None:
        calls: list[int] = []

        def on_failed() -> dict[str, str]:
            calls.append(1)
            return {"vm_id": "vm-new", "vm_auth_token": "NEW_VM_SECRET"}

        link = DeviceLink(
            {"vm_id": "vm-old", "vm_auth_token": "OLD_VM_SECRET"},
            "homelink-abc123",
            transport=FailingTransport(),
            tools=StubTools(),  # type: ignore[arg-type]
            reconnect_backoff=(0.01,),
            on_connection_failed=on_failed,
        )
        task = asyncio.create_task(link.run())
        for _ in range(500):
            if calls:
                break
            await asyncio.sleep(0.002)
        await asyncio.sleep(0.05)  # enough for several reconnect attempts
        task.cancel()
        with pytest.raises(asyncio.CancelledError):
            await task
        assert calls == [1]
        assert link.vm == {"vm_id": "vm-new", "vm_auth_token": "NEW_VM_SECRET"}

    with caplog.at_level(logging.DEBUG):
        asyncio.run(scenario())
    assert "OLD_VM_SECRET" not in caplog.text
    assert "NEW_VM_SECRET" not in caplog.text


class FakeAuth:
    def __init__(self, *, fail: bool = False) -> None:
        self.fail = fail
        self.calls: list[str] = []

    def refresh(self) -> dict[str, Any]:
        self.calls.append("refresh")
        if self.fail:
            raise AuthError("refresh_failed")
        return {"status": "refreshed", "enrolled": True, "message": "device token refreshed"}

    def vm_credentials(self) -> dict[str, str]:
        return {"vm_id": "vm-new", "vm_auth_token": "NEW_VM_SECRET"}

    def status(self) -> dict[str, Any]:
        return {"enrolled": True, "vm_ready": True}

    def node_id(self) -> str:
        return "homelink-abc123"


def test_daemon_refreshes_best_effort_at_startup(monkeypatch, capsys):
    auth = FakeAuth()

    class FakeLink:
        async def run(self) -> None:
            return None

        async def close(self) -> None:
            return None

    monkeypatch.setattr(cli, "_device_auth_factory", lambda: auth, raising=False)
    monkeypatch.setattr(cli, "_device_link_factory", lambda *a, **k: FakeLink(), raising=False)
    assert cli.main(["device", "daemon", "--once"]) == 0
    assert auth.calls == ["refresh"]
    assert "NEW_VM_SECRET" not in capsys.readouterr().out


def test_device_refresh_command_output_is_fixed(monkeypatch, capsys):
    monkeypatch.setattr(cli, "_device_auth_factory", lambda: FakeAuth(), raising=False)
    assert cli.main(["device", "refresh", "--json"]) == 0
    assert json.loads(capsys.readouterr().out) == {
        "status": "refreshed",
        "enrolled": True,
        "message": "device token refreshed",
    }

    monkeypatch.setattr(cli, "_device_auth_factory", lambda: FakeAuth(fail=True), raising=False)
    assert cli.main(["device", "refresh"]) == 1
    captured = capsys.readouterr()
    assert captured.err.strip() == "error: refresh_failed"
    assert captured.out == ""


def test_device_help_lists_refresh(capsys):
    with pytest.raises(SystemExit) as exc:
        cli.main(["device", "--help"])
    assert exc.value.code == 0
    assert "refresh" in capsys.readouterr().out


def test_tui_prepare_refreshes_best_effort(monkeypatch):
    import muse_cli_bridge.__main__ as bridge_main
    from muse_cli_bridge.device.lock import DeviceDaemonLock

    calls: list[int] = []
    monkeypatch.setattr(
        bridge_main, "_refresh_device_credentials", lambda: calls.append(1), raising=False
    )
    monkeypatch.setattr(
        "muse_cli_bridge.device.auth.DeviceAuth.status",
        lambda self: {"enrolled": True},
        raising=False,
    )
    monkeypatch.setattr(DeviceDaemonLock, "acquire", lambda self: False)
    assert bridge_main._prepare_device(None, None) is None  # type: ignore[arg-type]
    assert calls == [1]
