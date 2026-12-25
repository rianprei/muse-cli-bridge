"""Agent 03 — offline hardening tests for device auth state and refresh.

Everything uses an injected ``rq`` and ``tmp_path``; no sockets, real cookies
or real credentials are involved. Token-looking strings are sentinels only.
"""

from __future__ import annotations

import asyncio
import json
import logging
import threading
import time
from pathlib import Path
from typing import Any

import pytest
from muse_cli_bridge.device import auth as mod
from muse_cli_bridge.device.auth import DEVICE_ROOT, AuthError, DeviceAuth

REFRESH_URL = DEVICE_ROOT + "/device_token/refresh"
FETCH_URL = DEVICE_ROOT + "/fetch_vms"
CONTACT = "me@example.com"
OTP = "123456"


class Response:
    def __init__(self, payload: object, status: int = 200) -> None:
        self.status_code = status
        self._payload = payload

    def json(self) -> object:
        return self._payload


class FakeRq:
    """Record calls and serve canned responses; overrides may raise."""

    def __init__(self, overrides: dict[tuple[str, str], Any] | None = None) -> None:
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
        if callable(handler):
            return handler(kwargs)
        if isinstance(handler, Response):
            return handler
        return Response({})


def _enrolled(
    tmp_path: Path,
    *,
    mode: int = 0o600,
    refresh: str = "OLD_REFRESH",
    vm_token: str = "OLD_VM_SECRET",
    vm_id: str = "vm-1",
) -> Path:
    path = tmp_path / "device.json"
    path.write_text(json.dumps({"agent": {
        "node_id": "homelink-abc123",
        "sdk_token": "mgst_SECRET_SDK",
        "device": {"access_token": "OLD_ACCESS", "refresh_token": refresh},
        "vm": {"vm_id": vm_id, "vm_auth_token": vm_token},
    }}), encoding="utf-8")
    path.chmod(mode)
    return path


def _pair_response(access: str = "NEW_ACCESS", refresh: str = "NEW_REFRESH") -> Response:
    return Response({"payload": {"access_token": access, "refresh_token": refresh}})


def _list_response(*vms: dict[str, Any]) -> Response:
    return Response({"vm_list": list(vms)})


# -- atomic writes -----------------------------------------------------------


def test_write_is_atomic_0600_and_preserves_other_sections(tmp_path: Path) -> None:
    path = tmp_path / "device.json"
    path.write_text(json.dumps({"registered": True, "agent": {"sdk_token": "OLD"}}), encoding="utf-8")
    path.chmod(0o600)

    # A stale temp path poisoned with a symlink must not be reused or followed.
    victim = tmp_path / "victim.txt"
    victim.write_text("UNTOUCHED", encoding="utf-8")
    poisoned = tmp_path / (path.name + ".tmp")
    poisoned.symlink_to(victim)

    DeviceAuth(path, rq=FakeRq())._write({"sdk_token": "mgst_NEW"})

    assert victim.read_text(encoding="utf-8") == "UNTOUCHED"
    assert poisoned.is_symlink()  # left alone; a fresh unique temp was used
    assert not list(tmp_path.glob("device.json.*.tmp"))
    assert path.stat().st_mode & 0o777 == 0o600
    saved = json.loads(path.read_text(encoding="utf-8"))
    assert saved["registered"] is True
    assert saved["agent"] == {"sdk_token": "mgst_NEW"}


def test_write_failure_is_a_fixed_code(monkeypatch: pytest.MonkeyPatch, tmp_path: Path, caplog: Any) -> None:
    def explode(**_: Any) -> tuple[int, str]:
        raise OSError("path with mgst_SECRET value")

    monkeypatch.setattr(mod.tempfile, "mkstemp", explode)
    path = tmp_path / "device.json"
    with caplog.at_level(logging.DEBUG):
        with pytest.raises(AuthError) as exc:
            DeviceAuth(path, rq=FakeRq())._write({"sdk_token": "mgst_SECRET"})
    assert exc.value.code == "state_write_failed"
    assert "SECRET" not in str(exc.value)
    assert "SECRET" not in caplog.text
    assert not path.exists()


def test_enrolment_does_not_commit_a_half_enrolled_state(tmp_path: Path) -> None:
    """Mint succeeds but fetch_vms fails: no device pair is persisted."""
    path = tmp_path / "device.json"
    rq = FakeRq({
        ("GET", mod.SDK_TOKENS_URL): Response({"tokens": []}),
        ("POST", mod.SDK_TOKENS_URL): Response({"token": "mgst_SDK", "sdkToken": {"id": "sk-1"}}),
        ("POST", mod.AUTH_ROOT + "/hatch/auth/start"): Response({"access_token": "START"}),
        ("POST", mod.AUTH_ROOT + "/hatch/auth/login_options"): Response({}),
        ("POST", mod.AUTH_ROOT + "/hatch/auth/send_otp"): Response({"auth_state": "STATE"}),
    })
    auth = DeviceAuth(path, rq=rq)
    asyncio.run(auth.enroll(contact=CONTACT))
    before = path.read_bytes()

    rq.overrides[("POST", mod.AUTH_ROOT + "/hatch/auth/confirm_otp")] = Response(
        {"abra_access_token": "ABRA"}
    )
    rq.overrides[("POST", mod.DEVICE_ROOT + "/device_token/mint")] = Response(
        {"access_token": "MINT_ACCESS", "refresh_token": "MINT_REFRESH"}
    )
    rq.overrides[("GET", FETCH_URL)] = Response({"error": "server detail"}, status=503)

    with pytest.raises(AuthError) as exc:
        asyncio.run(auth.enroll(otp=OTP))
    assert exc.value.code == "fetch_vms_failed"
    assert path.read_bytes() == before
    assert auth.status()["code_pending"] is True

    # A retry with a working fetch commits the pair and VM in one write.
    rq.overrides[("GET", FETCH_URL)] = _list_response(
        {"vm_id": "vm-1", "vm_auth_token": "VM_FRESH"}
    )
    assert asyncio.run(auth.enroll(otp=OTP))["status"] == "enrolled"
    assert auth.status()["code_pending"] is False
    assert auth.status()["enrolled"] is True


# -- concurrent refresh -----------------------------------------------------


def test_concurrent_refresh_never_reuses_a_spent_token(tmp_path: Path) -> None:
    path = _enrolled(tmp_path)
    seen: list[str] = []
    guard = threading.Lock()

    def on_refresh(kwargs: dict[str, Any]) -> Response:
        bearer = kwargs["headers"]["Authorization"]
        with guard:
            seen.append(bearer)
            count = len(seen)
        time.sleep(0.01)  # widen the window a lock-free implementation would race in
        return _pair_response(f"NEW_ACCESS_{count}", f"NEW_REFRESH_{count}")

    def on_fetch(kwargs: dict[str, Any]) -> Response:
        access = kwargs["headers"]["Authorization"].removeprefix("Bearer ")
        return _list_response({"vm_id": "vm-1", "vm_auth_token": "VM_" + access})

    rq = FakeRq({("POST", REFRESH_URL): on_refresh, ("GET", FETCH_URL): on_fetch})
    results: list[dict[str, Any]] = []
    errors: list[str] = []

    def run() -> None:
        try:
            results.append(DeviceAuth(path, rq=rq).refresh())
        except AuthError as exc:
            errors.append(exc.code)

    threads = [threading.Thread(target=run) for _ in range(4)]
    for thread in threads:
        thread.start()
    for thread in threads:
        thread.join()

    assert seen.count("Bearer hatch_refresh:OLD_REFRESH") == 1
    assert len(set(seen)) == len(seen), "a single-use refresh token was reused"
    assert not errors, errors
    assert results and all(
        row == {"status": "refreshed", "enrolled": True, "message": "device token refreshed"}
        for row in results
    )
    raw = path.read_text(encoding="utf-8")
    assert "OLD_REFRESH" not in raw and "OLD_VM_SECRET" not in raw
    assert path.stat().st_mode & 0o777 == 0o600
    assert not list(tmp_path.glob("device.json.*.tmp"))


def test_refresh_detects_out_of_band_change_before_committing(tmp_path: Path, caplog: Any) -> None:
    path = _enrolled(tmp_path)

    def on_fetch(_kwargs: dict[str, Any]) -> Response:
        # Simulate a second process committing a newer pair mid-refresh.
        raw = json.loads(path.read_text(encoding="utf-8"))
        raw["agent"]["device"] = {
            "access_token": "OTHER_ACCESS", "refresh_token": "OTHER_REFRESH"
        }
        raw["agent"]["vm"] = {"vm_id": "vm-1", "vm_auth_token": "OTHER_VM_SECRET"}
        path.write_text(json.dumps(raw), encoding="utf-8")
        path.chmod(0o600)
        return _list_response({"vm_id": "vm-1", "vm_auth_token": "NEW_VM_SECRET"})

    rq = FakeRq({
        ("POST", REFRESH_URL): _pair_response(),
        ("GET", FETCH_URL): on_fetch,
    })
    with caplog.at_level(logging.DEBUG):
        with pytest.raises(AuthError) as exc:
            DeviceAuth(path, rq=rq).refresh()
    assert exc.value.code == "refresh_conflict"
    raw = path.read_text(encoding="utf-8")
    assert "OTHER_ACCESS" in raw
    for secret in ("NEW_ACCESS", "NEW_REFRESH", "NEW_VM_SECRET"):
        assert secret not in raw and secret not in caplog.text and secret not in str(exc.value)


# -- VM selection ------------------------------------------------------------


def test_refresh_skips_a_stale_vm_token(tmp_path: Path) -> None:
    path = _enrolled(tmp_path)
    rq = FakeRq({
        ("POST", REFRESH_URL): _pair_response(),
        ("GET", FETCH_URL): _list_response(
            {"vm_id": "vm-1", "vm_auth_token": "OLD_VM_SECRET"},  # stale, must be skipped
            {"vm_id": "vm-2", "vm_auth_token": "FRESH_VM_SECRET"},
        ),
    })
    DeviceAuth(path, rq=rq).refresh()
    assert DeviceAuth(path, rq=rq).vm_credentials() == {
        "vm_id": "vm-2", "vm_auth_token": "FRESH_VM_SECRET"
    }
    assert "OLD_VM_SECRET" not in path.read_text(encoding="utf-8")


def test_refresh_ignores_malformed_vm_entries(tmp_path: Path) -> None:
    path = _enrolled(tmp_path)
    rq = FakeRq({
        ("POST", REFRESH_URL): _pair_response(),
        ("GET", FETCH_URL): _list_response(
            {"vm_id": 123, "vm_auth_token": "WRONG_TYPE"},
            {"vm_id": "vm-bad", "vm_auth_token": None},
            "not a dict",
            {"vm_id": "vm-ok", "vm_auth_token": "GOOD_VM_SECRET"},
        ),
    })
    DeviceAuth(path, rq=rq).refresh()
    assert DeviceAuth(path, rq=rq).vm_credentials()["vm_id"] == "vm-ok"


def test_refresh_fails_when_every_vm_is_stale(tmp_path: Path) -> None:
    path = _enrolled(tmp_path)
    before = path.read_bytes()
    rq = FakeRq({
        ("POST", REFRESH_URL): _pair_response(),
        ("GET", FETCH_URL): _list_response(
            {"vm_id": "vm-1", "vm_auth_token": "OLD_VM_SECRET"}
        ),
    })
    with pytest.raises(AuthError) as exc:
        DeviceAuth(path, rq=rq).refresh()
    assert exc.value.code == "fetch_vms_failed"
    assert path.read_bytes() == before


# -- malformed state / permissions ------------------------------------------


@pytest.mark.parametrize("payload", [
    "{not json",
    "[]",
    "null",
    '{"agent": []}',
    '{"agent": {"device": "x", "vm": 7, "sdk_token": 9, "node_id": 5}}',
    (
        '{"agent": {"node_id": "homelink-abc123", "sdk_token": 9, '
        '"device": {"access_token": 1, "refresh_token": []}, '
        '"vm": {"vm_id": "vm-1", "vm_auth_token": 2}}}'
    ),
    (
        '{"agent": {"node_id": "homelink-abc123", "sdk_token": "mgst_SDK", '
        '"device": {"access_token": "A", "refresh_token": "R\\nX-Evil: 1"}, '
        '"vm": {"vm_id": "vm-1", "vm_auth_token": "V"}}}'
    ),
])
def test_malformed_state_is_fail_soft(tmp_path: Path, payload: str) -> None:
    path = tmp_path / "device.json"
    path.write_text(payload, encoding="utf-8")
    path.chmod(0o600)
    rq = FakeRq()
    auth = DeviceAuth(path, rq=rq)
    report = auth.status()
    assert report["enrolled"] is False
    assert report["device_pair_ready"] is False
    with pytest.raises(AuthError) as exc:
        auth.refresh()
    assert exc.value.code == "not_enrolled"
    assert rq.calls == [], "malformed tokens must never reach the wire"
    assert path.read_text(encoding="utf-8") == payload


def test_loose_permissions_and_non_regular_files_are_not_trusted(
    tmp_path: Path, caplog: Any
) -> None:
    loose = _enrolled(tmp_path, mode=0o644)
    before = loose.read_bytes()
    auth = DeviceAuth(loose, rq=FakeRq())
    with caplog.at_level(logging.DEBUG):
        assert all(value is False for value in auth.status().values())
        with pytest.raises(AuthError) as exc:
            auth.refresh()
        assert exc.value.code == "not_enrolled"

    target = tmp_path / "target.json"
    target.write_text(loose.read_text(encoding="utf-8"), encoding="utf-8")
    target.chmod(0o600)
    linked = tmp_path / "linked.json"
    linked.symlink_to(target)
    assert all(value is False for value in DeviceAuth(linked, rq=FakeRq()).status().values())

    directory = tmp_path / "directory.json"
    directory.mkdir()
    assert all(value is False for value in DeviceAuth(directory, rq=FakeRq()).status().values())
    assert loose.read_bytes() == before
    assert "OLD_REFRESH" not in caplog.text and "OLD_VM_SECRET" not in caplog.text


# -- fixed errors and contract ----------------------------------------------


def test_refresh_contract_endpoints_headers_and_fixed_result(tmp_path: Path) -> None:
    path = _enrolled(tmp_path, refresh="hatch_refresh:PREFIXED_SECRET")
    rq = FakeRq({
        ("POST", REFRESH_URL): _pair_response(),
        ("GET", FETCH_URL): _list_response({"vm_id": "vm-1", "vm_auth_token": "NEW_VM_SECRET"}),
    })
    result = DeviceAuth(path, rq=rq).refresh()
    assert result == {
        "status": "refreshed", "enrolled": True, "message": "device token refreshed"
    }
    assert all(isinstance(value, (str, bool)) for value in result.values())
    assert len(rq.calls) == 2
    method, url, kwargs = rq.calls[0]
    assert (method, url) == ("POST", "https://api.muse.ai/device_token/refresh")
    assert kwargs["headers"]["Authorization"] == "Bearer hatch_refresh:PREFIXED_SECRET"
    assert kwargs["json"] == {
        "device_id": "homelink-abc123", "sdk_token": "mgst_SECRET_SDK"
    }
    method, url, kwargs = rq.calls[1]
    assert (method, url) == ("GET", "https://api.muse.ai/fetch_vms")
    assert kwargs["headers"]["Authorization"] == "Bearer NEW_ACCESS"


def test_client_exception_with_secret_is_reduced_to_a_fixed_code(
    tmp_path: Path, caplog: Any
) -> None:
    path = _enrolled(tmp_path)
    before = path.read_bytes()
    rq = FakeRq({
        ("POST", REFRESH_URL): RuntimeError("NEW_REFRESH leaked in a client error")
    })
    with caplog.at_level(logging.DEBUG):
        with pytest.raises(AuthError) as exc:
            DeviceAuth(path, rq=rq).refresh()
    assert exc.value.code == "refresh_failed"
    assert "NEW_REFRESH" not in str(exc.value) and "NEW_REFRESH" not in caplog.text
    assert path.read_bytes() == before
    assert "OLD_REFRESH" in path.read_text(encoding="utf-8")
