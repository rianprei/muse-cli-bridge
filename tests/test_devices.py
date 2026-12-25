"""Tests for device-local registration (Task 10).

All state lives in ``tmp_path``. The Review Focus test proves a bare
``register()`` is a strict no-op: no file write, no registrar call and no
subprocess. A registration is a purely local, opaque id; no credential value,
hostname or network call is ever involved.
"""

from __future__ import annotations

import asyncio
import json

from muse_cli_bridge.devices import DEFAULT_DEVICE_STATE_PATH, DeviceManager


def _mode(path) -> str:
    return oct(path.stat().st_mode & 0o777)


# --- status is read-only ------------------------------------------------------


def test_status_is_read_only_and_secret_free(tmp_path):
    path = tmp_path / "device.json"
    manager = DeviceManager(path)
    status = manager.status()

    assert status["registered"] is False
    assert status["device_id"] is None
    assert "SECRET" not in json.dumps(status)
    assert not path.exists(), "status() must never create a state file"


def test_status_ignores_a_corrupt_state_file(tmp_path):
    path = tmp_path / "device.json"
    path.write_text("not json", encoding="utf-8")
    status = DeviceManager(path).status()
    assert status["registered"] is False
    assert status["device_id"] is None


# --- Review Focus: bare register changes nothing ------------------------------


def test_device_register_requires_yes(tmp_path, monkeypatch):
    """A bare register must not write state, call the registrar or spawn a child."""
    path = tmp_path / "device.json"
    path.write_text('{"registered": false}', encoding="utf-8")
    path.chmod(0o600)
    before = path.read_bytes()

    registrar_calls: list[str] = []

    def fake_registrar():
        registrar_calls.append("called")
        return "dev-cafe12345678"

    subprocess_calls: list[object] = []
    monkeypatch.setattr(
        "asyncio.create_subprocess_exec",
        lambda *args, **kwargs: subprocess_calls.append((args, kwargs)),
    )

    manager = DeviceManager(path, registrar=fake_registrar)
    result = asyncio.run(manager.register())

    assert result["status"] == "confirmation_required"
    assert path.read_bytes() == before, "bare register rewrote the state file"
    assert sorted(p.name for p in tmp_path.iterdir()) == ["device.json"], "bare register wrote a file"
    assert registrar_calls == [], "bare register called the registrar"
    assert subprocess_calls == [], "bare register spawned a subprocess"
    assert "SECRET" not in json.dumps(result)


# --- confirmed registration ---------------------------------------------------


def test_register_with_confirm_writes_0600_state(tmp_path):
    path = tmp_path / "device.json"
    manager = DeviceManager(path, registrar=lambda: "dev-cafe12345678")

    result = asyncio.run(manager.register(confirm=True))

    assert result["status"] == "registered"
    assert result["device_id"] == "dev-cafe12345678"
    assert result["registered"] is True
    assert _mode(path) == "0o600"
    stored = json.loads(path.read_text(encoding="utf-8"))
    assert stored["registered"] is True
    assert stored["device_id"] == "dev-cafe12345678"
    assert "SECRET" not in json.dumps(result)


def test_register_supports_an_async_registrar(tmp_path):
    path = tmp_path / "device.json"

    async def registrar():
        await asyncio.sleep(0)
        return "dev-abcdef123456"

    result = asyncio.run(DeviceManager(path, registrar=registrar).register(confirm=True))
    assert result["device_id"] == "dev-abcdef123456"


def test_register_is_idempotent(tmp_path):
    path = tmp_path / "device.json"
    calls: list[str] = []

    def registrar():
        calls.append("called")
        return "dev-1234567890ab"

    manager = DeviceManager(path, registrar=registrar)
    first = asyncio.run(manager.register(confirm=True))
    written = path.read_bytes()
    second = asyncio.run(manager.register(confirm=True))

    assert second["status"] == "already_registered"
    assert second["device_id"] == first["device_id"]
    assert path.read_bytes() == written
    assert calls == ["called"], "a second registration must not re-register"


def test_register_rejects_unsafe_registrar_output_without_writing(tmp_path):
    path = tmp_path / "device.json"
    manager = DeviceManager(path, registrar=lambda: "SECRET=dev-123")

    result = asyncio.run(manager.register(confirm=True))

    assert result["status"] == "registration_failed"
    assert "SECRET" not in json.dumps(result)
    assert not path.exists()


def test_register_survives_a_failing_registrar_without_writing(tmp_path):
    path = tmp_path / "device.json"

    def registrar():
        raise RuntimeError("SECRET behind the exception")

    result = asyncio.run(DeviceManager(path, registrar=registrar).register(confirm=True))

    assert result["status"] == "registration_failed"
    assert "SECRET" not in json.dumps(result)
    assert not path.exists()


def test_default_state_path_is_secret_free_metadata():
    # The constant is a path under the private config dir, never a credential.
    assert DEFAULT_DEVICE_STATE_PATH.name == "device.json"
    assert DEFAULT_DEVICE_STATE_PATH.parent.name == "muse-cli-bridge"


def test_registered_status_round_trips_without_exposing_extra_file_fields(tmp_path):
    path = tmp_path / "device.json"
    path.write_text(
        json.dumps(
            {
                "registered": True,
                "device_id": "dev-0badc0ffee12",
                "cookie": "SUPERSECRET_FILE_FIELD",
                "capabilities": ["local_files"],
                "approval_mode": "on-request",
                "registered_at": 1.0,
            }
        ),
        encoding="utf-8",
    )
    status = DeviceManager(path).status()
    assert status["registered"] is True
    assert status["device_id"] == "dev-0badc0ffee12"
    assert "SUPERSECRET_FILE_FIELD" not in json.dumps(status)
    assert "cookie" not in status


def test_register_0600_survives_a_second_manager(tmp_path):
    path = tmp_path / "device.json"
    asyncio.run(DeviceManager(path, registrar=lambda: "dev-aaaaaaaaaaaa").register(confirm=True))
    assert DeviceManager(path).status()["device_id"] == "dev-aaaaaaaaaaaa"
    assert _mode(path) == "0o600"


def test_device_status_reports_persisted_approval_mode(tmp_path, monkeypatch) -> None:
    from muse_cli_bridge.device.tools import save_approval_mode
    from muse_cli_bridge.devices import DeviceManager

    home = tmp_path / "home"
    home.mkdir()
    monkeypatch.setenv("HOME", str(home))
    assert DeviceManager(tmp_path / "device.json").status()["approval_mode"] == "on-request"
    assert save_approval_mode("auto") == "auto"
    assert DeviceManager(tmp_path / "device.json").status()["approval_mode"] == "auto"


def test_local_register_preserves_the_enrolment_section(tmp_path):
    """A legacy local register must never destroy a real device pairing."""
    path = tmp_path / "device.json"
    enrolled = {
        "agent": {
            "node_id": "homelink-abc123",
            "sdk_token": "SECRET_SDK",
            "device": {"access_token": "A", "refresh_token": "R"},
            "vm": {"vm_id": "vm-1", "vm_auth_token": "V"},
        }
    }
    path.write_text(json.dumps(enrolled), encoding="utf-8")
    path.chmod(0o600)
    manager = DeviceManager(path, registrar=lambda: "dev-cafe12345678")
    asyncio.run(manager.register(confirm=True))
    stored = json.loads(path.read_text(encoding="utf-8"))
    assert stored["agent"] == enrolled["agent"]
    assert stored["registered"] is True
    assert stored["device_id"] == "dev-cafe12345678"
