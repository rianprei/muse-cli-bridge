"""Offline tests for real device enrolment (no network, no cookies)."""

from __future__ import annotations

import asyncio
import json
import logging
from pathlib import Path

import pytest
from muse_cli_bridge.device.auth import AuthError, DeviceAuth, normalize_otp
from muse_cli_bridge.devices import DeviceManager

CONTACT = "me@example.com"
OTP = "123456"


class Response:
    def __init__(self, payload: object, status: int = 200) -> None:
        self.status_code = status
        self._payload = payload

    def json(self) -> object:
        return self._payload


class FakeRq:
    """Minimal ``rq`` stand-in; records calls and never opens a socket."""

    def __init__(self, **overrides: object) -> None:
        self.calls: list[tuple[str, str, dict]] = []
        self.overrides = overrides

    def get(self, url: str, **kwargs: object) -> Response:
        return self._respond("GET", url, kwargs)

    def post(self, url: str, **kwargs: object) -> Response:
        return self._respond("POST", url, kwargs)

    def _respond(self, method: str, url: str, kwargs: dict) -> Response:
        self.calls.append((method, url, kwargs))
        handler = self.overrides.get((method, url))
        if handler is not None:
            return handler(kwargs)  # type: ignore[operator]
        defaults = {
            ("GET", "https://gadgets.muse.ai/api/sdk-tokens"): {
                "tokens": [],
                "maxActiveTokens": 5,
            },
            ("POST", "https://gadgets.muse.ai/api/sdk-tokens"): {
                "token": "mgst_SECRET_SDK",
                "sdkToken": {"id": "sk-1"},
            },
            ("POST", "https://hatch-api.meta.ai/hatch/auth/start"): {
                "access_token": "START_SECRET_TOKEN",
            },
            ("POST", "https://hatch-api.meta.ai/hatch/auth/login_options"): {},
            ("POST", "https://hatch-api.meta.ai/hatch/auth/send_otp"): {
                "auth_state": "AUTH_SECRET_STATE"
            },
            ("POST", "https://hatch-api.meta.ai/hatch/auth/confirm_otp"): {
                "abra_access_token": "ABRA_SECRET_TOKEN",
                "abra_user_id": "user-1",
            },
            ("POST", "https://api.muse.ai/device_token/mint"): {
                "access_token": "DEVICE_SECRET_ACCESS",
                "refresh_token": "DEVICE_SECRET_REFRESH",
            },
            ("GET", "https://api.muse.ai/fetch_vms"): {
                "vm_list": [
                    {"vm_id": "vm-abc", "vm_auth_token": "VM_SECRET_TOKEN"},
                ]
            },
        }
        return Response(defaults.get((method, url), {}))


def _auth(path, rq):
    return DeviceAuth(path, rq=rq)


def test_two_phase_enrolment_persists_only_tokens_and_ids(tmp_path):
    path = tmp_path / "device.json"
    rq = FakeRq()
    auth = _auth(path, rq)

    sent = asyncio.run(auth.enroll(contact=CONTACT))
    assert sent == {
        "status": "code_sent",
        "enrolled": False,
        "message": "verification code sent; confirm with --otp",
    }
    assert not auth.status()["enrolled"]
    assert auth.status()["code_pending"] is True

    result = asyncio.run(auth.enroll(otp=OTP))
    assert result["status"] == "enrolled"
    status = auth.status()
    assert status["enrolled"] is True
    assert status["vm_ready"] is True
    assert all(isinstance(value, bool) for value in status.values()), status

    vm = auth.vm_credentials()
    assert vm["vm_id"] == "vm-abc"
    assert vm["vm_auth_token"] == "VM_SECRET_TOKEN"
    assert auth.node_id().startswith("homelink-")

    raw = path.read_text(encoding="utf-8")
    assert path.stat().st_mode & 0o777 == 0o600
    # Tokens/ids are stored, but no contact, OTP, cookie or password is.
    for forbidden in (CONTACT, "otp_code", OTP, "cookie", "password", "START_SECRET"):
        assert forbidden not in raw
    assert "VM_SECRET_TOKEN" in raw

    otp_call = next(kwargs for method, url, kwargs in rq.calls if url.endswith("confirm_otp"))
    assert otp_call["json"]["otp_code"] == OTP
    assert otp_call["headers"]["Authorization"] == "Bearer START_SECRET_TOKEN"
    assert all(kwargs["headers"]["X-API-Version"] == "1.0.0" for _, _, kwargs in rq.calls)


def test_sdk_token_is_reused_when_one_exists(tmp_path):
    rq = FakeRq()
    rq.overrides[("GET", "https://gadgets.muse.ai/api/sdk-tokens")] = lambda _: Response(
        {"tokens": [{"token": "mgst_EXISTING", "id": "sk-9"}], "maxActiveTokens": 5}
    )
    auth = _auth(tmp_path / "device.json", rq)
    asyncio.run(auth.enroll(contact=CONTACT))
    assert not any(url.endswith("/api/sdk-tokens") and method == "POST" for method, url, _ in rq.calls)


def test_legacy_local_state_survives_enrolment(tmp_path):
    path = tmp_path / "device.json"
    asyncio.run(DeviceManager(path).register(confirm=True))
    before = DeviceManager(path).status()

    asyncio.run(_auth(path, FakeRq()).enroll(contact=CONTACT))
    after = DeviceManager(path).status()
    assert before == after, "legacy --yes state must not be damaged by enrolment"
    assert path.stat().st_mode & 0o777 == 0o600


def test_fixed_errors_never_carry_values(tmp_path, caplog):
    auth = _auth(tmp_path / "device.json", FakeRq())
    with caplog.at_level(logging.DEBUG):
        with pytest.raises(AuthError) as bad:
            asyncio.run(auth.enroll(contact=CONTACT, otp="abc"))
        assert bad.value.code == "otp_format"
        assert "abc" not in str(bad.value)

        def broken(_kwargs):
            return Response({"error": "SECRET SERVER DETAIL"}, status=500)

        failing = FakeRq()
        failing.overrides[("POST", "https://hatch-api.meta.ai/hatch/auth/start")] = broken
        with pytest.raises(AuthError) as failed:
            asyncio.run(_auth(tmp_path / "other.json", failing).enroll(contact=CONTACT))
        assert failed.value.code == "auth_start_failed"
    assert "SECRET" not in caplog.text
    assert "START_SECRET" not in caplog.text


def test_otp_normalization():
    assert normalize_otp("12 34-56") == "123456"
    assert normalize_otp("１２３４５６") == "123456"
    with pytest.raises(AuthError):
        normalize_otp("12345")


def test_status_does_not_expose_values(tmp_path):
    path = tmp_path / "device.json"
    path.write_text(
        json.dumps({"agent": {"sdk_token": "SECRET", "vm": {"vm_id": "vm-1"}}}),
        encoding="utf-8",
    )
    report = _auth(path, FakeRq()).status()
    assert "SECRET" not in json.dumps(report)
    assert "vm-1" not in json.dumps(report)


def test_sdk_token_request_carries_browser_headers(monkeypatch, tmp_path):
    """gadgets.muse.ai requires same-origin headers and the signed-in cookies."""
    from muse_cli_bridge.device import auth as mod

    cookie = tmp_path / "cookies.txt"
    cookie.write_text("#HttpOnly_muse.ai\tTRUE\t/\tTRUE\t0\thatch_sess\tSENTINEL\n", encoding="utf-8")
    cookie.chmod(0o600)
    monkeypatch.setattr(
        mod.Path, "home", classmethod(lambda cls: tmp_path.parent)
    )
    # Use the real home layout by patching the constructed path instead.
    monkeypatch.setattr(
        mod,
        "SDK_TOKENS_URL",
        "https://gadgets.muse.ai/api/sdk-tokens",
    )
    seen: dict = {}

    class FakeRq:
        @staticmethod
        def get(url, **kwargs):
            seen.update(kwargs)
            return type("R", (), {"status_code": 200, "json": lambda self: {"tokens": []}})()

    kwargs = mod.DeviceAuth._http_kwargs(None, None, mod.SDK_TOKENS_URL)
    assert kwargs["headers"]["Origin"] == "https://gadgets.muse.ai"
    assert kwargs["headers"]["Sec-Fetch-Site"] == "same-origin"


def test_non_gadget_request_has_no_cookie_header():
    from muse_cli_bridge.device import auth as mod

    kwargs = mod.DeviceAuth._http_kwargs("bearer", {"x": 1}, "https://api.muse.ai/fetch_vms")
    assert "Cookie" not in kwargs["headers"]
    assert kwargs["headers"]["Authorization"] == "Bearer bearer"
    assert kwargs["json"] == {"x": 1}


def test_sdk_issue_payload_has_terms_version():
    """The gadgets endpoint rejects issuance without termsVersion (HTTP 400)."""
    from muse_cli_bridge.device import auth as mod

    assert mod.SDK_TERMS_VERSION == "2026-10-02-en"
    source = (Path(mod.__file__).parent / "auth.py").read_text(encoding="utf-8")
    assert '"label": SDK_LABEL' in source and '"termsVersion": SDK_TERMS_VERSION' in source


def test_request_accepts_201_created():
    """Token issuance answers 201 Created, not 200."""
    from muse_cli_bridge.device import auth as mod

    fake = type("R", (), {"status_code": 201, "json": lambda self: {"token": "mgst_test"}})()
    rq = type("FakeRq", (), {"post": staticmethod(lambda *a, **k: fake)})()
    agent = mod.DeviceAuth(rq=rq)
    assert agent._request("POST", "https://example.invalid/", body={})["token"] == "mgst_test"


def _enrolled_state(tmp_path: Path) -> Path:
    state = tmp_path / "device.json"
    state.write_text(json.dumps({"agent": {
        "node_id": "homelink-abc123",
        "sdk_token": "mgst_SECRET_SDK",
        "device": {"access_token": "OLD_ACCESS", "refresh_token": "OLD_REFRESH"},
        "vm": {"vm_id": "vm-1", "vm_auth_token": "OLD_VM_SECRET"},
    }}), encoding="utf-8")
    state.chmod(0o600)
    return state


def test_refresh_renews_vm_token_with_exact_contract(tmp_path: Path) -> None:
    from muse_cli_bridge.device.auth import DEVICE_ROOT, DeviceAuth

    state = _enrolled_state(tmp_path)
    rq = FakeRq()
    rq.overrides = {
        ("POST", DEVICE_ROOT + "/device_token/refresh"): lambda kwargs: Response({
            "payload": {"access_token": "NEW_ACCESS", "refresh_token": "NEW_REFRESH"},
        }),
        ("GET", DEVICE_ROOT + "/fetch_vms"): lambda kwargs: Response({
            "vm_list": [
                {"vm_id": "vm-other", "vm_auth_token": "OTHER_SECRET"},
                {"vm_id": "vm-1", "vm_auth_token": "NEW_VM_SECRET"},
            ],
        }),
    }
    auth = DeviceAuth(path=state, rq=rq)
    result = auth.refresh()
    assert result == {"status": "refreshed", "enrolled": True,
                      "message": "device token refreshed"}
    post = [c for c in rq.calls if c[0] == "POST"][0]
    assert post[2]["headers"]["Authorization"] == "Bearer hatch_refresh:OLD_REFRESH"
    assert post[2]["json"] == {"device_id": "homelink-abc123", "sdk_token": "mgst_SECRET_SDK"}
    get = [c for c in rq.calls if c[0] == "GET"][0]
    assert get[2]["headers"]["Authorization"] == "Bearer NEW_ACCESS"
    assert auth.vm_credentials() == {"vm_id": "vm-1", "vm_auth_token": "NEW_VM_SECRET"}
    assert state.stat().st_mode & 0o777 == 0o600
    assert "OLD_VM_SECRET" not in state.read_text(encoding="utf-8")


def test_refresh_failure_keeps_state(tmp_path: Path) -> None:
    from muse_cli_bridge.device.auth import DEVICE_ROOT, DeviceAuth

    state = _enrolled_state(tmp_path)
    before = state.read_text(encoding="utf-8")
    rq = FakeRq()
    rq.overrides = {
        ("POST", DEVICE_ROOT + "/device_token/refresh"): lambda kwargs: Response(
            {"error": "x"}, status=401
        ),
    }
    auth = DeviceAuth(path=state, rq=rq)
    with pytest.raises(AuthError) as exc:
        auth.refresh()
    assert exc.value.code == "refresh_failed"
    assert state.read_text(encoding="utf-8") == before
