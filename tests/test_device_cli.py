"""CLI surface tests for device enrolment and daemon wiring."""

from __future__ import annotations

import json

import pytest
from muse_cli_bridge.cli import main
from muse_cli_bridge.device.auth import AuthError


class FakeAuth:
    def __init__(self, *, enrolled: bool = False, fail: bool = False) -> None:
        self.enrolled = enrolled
        self.fail = fail
        self.calls: list[tuple[str | None, str | None]] = []

    async def enroll(self, contact=None, otp=None):
        self.calls.append((contact, otp))
        if self.fail:
            raise AuthError("send_otp_failed")
        if otp is not None:
            return {"status": "enrolled", "enrolled": True, "message": "device enrolled"}
        return {"status": "code_sent", "enrolled": False, "message": "verification code sent"}

    def status(self):
        return {
            "enrolled": self.enrolled,
            "sdk_token_ready": self.enrolled,
            "device_pair_ready": self.enrolled,
            "vm_ready": self.enrolled,
            "code_pending": False,
        }

    def vm_credentials(self):
        if not self.enrolled:
            raise AuthError("not_enrolled")
        return {"vm_id": "vm-abc", "vm_auth_token": "VM_SECRET"}

    def node_id(self):
        return "homelink-abc123"


def _patch_auth(monkeypatch, auth):
    monkeypatch.setattr("muse_cli_bridge.cli._device_auth_factory", lambda: auth, raising=False)


def test_enroll_two_phases_via_cli(capsys, monkeypatch):
    auth = FakeAuth()
    _patch_auth(monkeypatch, auth)
    assert main(["device", "enroll", "--contact", "me@example.com"]) == 0
    assert json.loads(capsys.readouterr().out)["status"] == "code_sent"

    monkeypatch.setattr("muse_cli_bridge.cli.getpass.getpass", lambda _prompt="": "123456")
    assert main(["device", "enroll"]) == 0
    row = json.loads(capsys.readouterr().out)
    assert row == {"status": "enrolled", "enrolled": True, "message": "device enrolled"}
    assert auth.calls == [("me@example.com", None), (None, "123456")]


def test_enroll_error_is_fixed_and_secret_free(capsys, monkeypatch):
    _patch_auth(monkeypatch, FakeAuth(fail=True))
    assert main(["device", "enroll", "--contact", "me@example.com"]) == 1
    captured = capsys.readouterr()
    assert "SECRET" not in captured.out + captured.err
    assert captured.err.strip() == "error: device enrolment failed"


def test_daemon_requires_enrolment(capsys, monkeypatch):
    _patch_auth(monkeypatch, FakeAuth(enrolled=False))
    assert main(["device", "daemon"]) == 1
    assert "not enrolled" in capsys.readouterr().err


def test_daemon_runs_the_injected_link(capsys, monkeypatch):
    runs: list[bool] = []

    class FakeLink:
        def __init__(self) -> None:
            self.closed = False

        async def run(self) -> None:
            runs.append(True)

        async def close(self) -> None:
            self.closed = True

    link = FakeLink()
    monkeypatch.setattr(
        "muse_cli_bridge.cli._device_link_factory", lambda *a, **k: link, raising=False
    )
    assert main(["device", "daemon", "--workspace", ".", "--once"]) == 0
    assert runs == [True]
    assert link.closed is True
    assert capsys.readouterr().out == ""


def test_status_reports_enrollment_without_values(capsys, monkeypatch, tmp_path):
    from muse_cli_bridge.devices import DeviceManager

    # The manager's default path is bound at import time, so patch the factory
    # instead of HOME: the test must never read the operator's real state.
    monkeypatch.setattr(
        "muse_cli_bridge.cli._device_manager_factory",
        lambda: DeviceManager(tmp_path / "device.json"),
        raising=False,
    )
    _patch_auth(monkeypatch, FakeAuth(enrolled=True))
    assert main(["device", "status", "--json"]) == 0
    row = json.loads(capsys.readouterr().out)
    assert row["registered"] is False
    assert row["enrollment"]["enrolled"] is True
    assert "VM_SECRET" not in json.dumps(row)


def test_legacy_local_register_still_requires_yes(capsys, monkeypatch, tmp_path):
    from muse_cli_bridge.devices import DeviceManager

    manager = DeviceManager(tmp_path / "device.json", registrar=lambda: "dev-abcdef123456")
    monkeypatch.setattr(
        "muse_cli_bridge.cli._device_manager_factory", lambda: manager, raising=False
    )
    assert main(["device", "register"]) == 0
    assert "--yes" in capsys.readouterr().err
    assert main(["device", "register", "--yes"]) == 0
    assert json.loads(capsys.readouterr().out)["device_id"] == "dev-abcdef123456"


def test_device_mode_cli_sets_and_reads_auto(capsys, monkeypatch, tmp_path) -> None:
    monkeypatch.setenv("HOME", str(tmp_path))
    assert main(["device", "mode"]) == 0
    assert json.loads(capsys.readouterr().out) == {"mode": "on-request"}
    assert main(["device", "mode", "auto", "--json"]) == 0
    assert json.loads(capsys.readouterr().out) == {"mode": "auto"}
    assert main(["device", "mode"]) == 0
    assert json.loads(capsys.readouterr().out) == {"mode": "auto"}
    assert main(["device", "mode", "bogus"]) == 1
    assert "invalid_approval_mode" in capsys.readouterr().err


@pytest.fixture(autouse=True)
def _isolated_home(tmp_path, monkeypatch):
    """Never read the operator's real device/approval state from a test."""
    home = tmp_path / "home"
    home.mkdir(exist_ok=True)
    monkeypatch.setenv("HOME", str(home))
