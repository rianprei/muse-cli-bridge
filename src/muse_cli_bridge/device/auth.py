"""Enrol this PC as a Muse device and persist only opaque tokens/ids.

The flow mirrors the one the Muse web app uses (see the vendored
``src_core_pc-auth.js`` / ``src_web.js`` reference):

1. find or issue an SDK token at ``gadgets.muse.ai``;
2. ``POST /hatch/auth/start`` -> ``login_options`` -> ``send_otp`` ->
   ``confirm_otp`` on ``hatch-api.meta.ai``;
3. ``POST /device_token/mint`` and ``GET /fetch_vms`` on ``api.muse.ai``.

The two CLI phases are separate processes, so the in-flight login state (ids and
short-lived auth tokens) is checkpointed in the same 0600 ``device.json`` the
legacy local registration uses. No cookie, password, OTP value or response body
is ever written to disk, logged, returned in an error or shown by ``status()``.

State files are private and single-writer: every mutation is serialised by an
in-process reentrant lock plus an advisory lock on a sidecar file, and is
committed with a unique temp file + ``os.replace``. Readers only ever see a
complete old or new file. A file with loose permissions, an unexpected type or
a non-regular inode is ignored rather than trusted. Failures are fixed codes.
"""

from __future__ import annotations

import fcntl
import json
import logging
import os
import re
import secrets
import stat
import tempfile
import threading
import time
from collections.abc import Iterator
from contextlib import contextmanager, suppress
from pathlib import Path
from typing import Any

from ..devices import DEFAULT_DEVICE_STATE_PATH

log = logging.getLogger(__name__)

SDK_TOKENS_URL = "https://gadgets.muse.ai/api/sdk-tokens"
AUTH_ROOT = "https://hatch-api.meta.ai"
DEVICE_ROOT = "https://api.muse.ai"
SDK_LABEL = "muser CLI"
# The gadgets.muse.ai UI sends this with every token issuance; omitting it
# answers 400 {"error":"invalid"} even with valid cookies and headers.
SDK_TERMS_VERSION = "2026-10-02-en"
API_VERSION = "1.0.0"
AUTH_TIMEOUT = 25.0
SECTION = "agent"
_NODE_PREFIX = "homelink-"
_SAFE_CONTACT = re.compile(r"^[^\x00-\x1f\x7f]{1,320}$")
_FLEXIBLE_OTP = re.compile(r"^\d{6}$")
# Opaque token/id values may not carry control characters (header injection)
# and are length bounded so a malformed file cannot produce a huge header.
_SAFE_TOKEN = re.compile(r"^[^\x00-\x1f\x7f]{1,4096}$")
_SAFE_TEXT = re.compile(r"^[^\x00-\x1f\x7f]{1,256}$")
_NODE_ID = re.compile(r"^homelink-[A-Za-z0-9_-]{1,128}$")

# Locks are keyed by absolute path so two DeviceAuth objects pointing at the
# same file still serialise. The registry itself is tiny and process-global.
_state_locks: dict[str, Any] = {}
_state_locks_guard = threading.Lock()
_lock_depth = threading.local()


def _lock_for(path: Path) -> Any:
    """Return the reentrant lock guarding ``path`` in this process."""
    key = str(path.absolute())
    with _state_locks_guard:
        lock = _state_locks.get(key)
        if lock is None:
            lock = threading.RLock()
            _state_locks[key] = lock
        return lock


class AuthError(RuntimeError):
    """Authentication failed. ``code`` is fixed and never carries a value."""

    def __init__(self, code: str) -> None:
        super().__init__(code)
        self.code = code


def normalize_otp(value: str) -> str:
    """Normalise a 6-digit OTP; raise a fixed error without echoing the value."""
    if not isinstance(value, str):
        raise AuthError("otp_format")
    folded = "".join(
        chr(ord(char) - 0xFEE0) if 0xFF10 <= ord(char) <= 0xFF19 else char
        for char in value
    )
    cleaned = re.sub(r"[\s-]+", "", folded)
    if not _FLEXIBLE_OTP.match(cleaned):
        raise AuthError("otp_format")
    return cleaned


class DeviceAuth:
    """Drive device enrolment with an injectable HTTP layer (offline tests)."""

    def __init__(
        self,
        path: Path | str | None = None,
        *,
        rq: Any = None,
        timeout: float = AUTH_TIMEOUT,
    ) -> None:
        self.path = Path(path) if path is not None else DEFAULT_DEVICE_STATE_PATH
        self._rq = rq
        self.timeout = timeout

    # -- storage -------------------------------------------------------------

    @contextmanager
    def _state_lock(self) -> Iterator[None]:
        """Serialise state mutations across threads and processes.

        The thread lock is reentrant (nested helpers may hold it); the advisory
        lock uses a stable sidecar file because the state file itself is
        replaced on every write. Lock trouble is fail-soft: the thread lock
        still protects in-process callers and no credential text is logged.
        """
        with _lock_for(self.path):
            depth = getattr(_lock_depth, "value", 0)
            if depth:
                yield  # this thread already owns the lock
                return
            fd: int | None = None
            try:
                self.path.parent.mkdir(parents=True, exist_ok=True, mode=0o700)
                fd = os.open(
                    self.path.with_name(self.path.name + ".lock"),
                    os.O_RDWR | os.O_CREAT,
                    0o600,
                )
                with suppress(OSError):
                    os.fchmod(fd, 0o600)
                fcntl.flock(fd, fcntl.LOCK_EX)
            except OSError:
                if fd is not None:
                    with suppress(OSError):
                        os.close(fd)
                fd = None
            _lock_depth.value = depth + 1
            try:
                yield
            finally:
                _lock_depth.value = depth
                if fd is not None:
                    with suppress(OSError):
                        fcntl.flock(fd, fcntl.LOCK_UN)
                    with suppress(OSError):
                        os.close(fd)

    def _read(self) -> dict[str, Any]:
        """Return validated state; malformed or loose files degrade to empty."""
        try:
            info = self.path.stat()  # follows a symlink; never blocks on a FIFO
        except OSError:
            return {}
        if (
            not stat.S_ISREG(info.st_mode)
            or stat.S_IMODE(info.st_mode) & 0o077
            or self.path.is_symlink()
        ):
            log.warning("device auth state ignored: unsafe file")
            return {}
        try:
            data = json.loads(self.path.read_text(encoding="utf-8"))
        except (OSError, UnicodeError, ValueError):
            log.debug("device auth state unreadable")
            return {}
        return data if isinstance(data, dict) else {}

    def _agent(self, raw: dict[str, Any] | None = None) -> dict[str, Any]:
        state = (raw if raw is not None else self._read()).get(SECTION)
        return dict(state) if isinstance(state, dict) else {}

    def _write(self, agent: dict[str, Any]) -> None:
        """Atomically merge the agent section into device.json, mode 0600.

        A unique temp name (created O_EXCL) cannot be symlinked or clobbered by
        a concurrent writer, and ``os.replace`` publishes it in one step. The
        merge re-reads the file so unrelated sections survive.
        """
        with self._state_lock():
            raw = self._read()
            raw[SECTION] = dict(agent)
            fd = -1
            try:
                self.path.parent.mkdir(parents=True, exist_ok=True, mode=0o700)
                fd, tmp_name = tempfile.mkstemp(
                    prefix=self.path.name + ".", suffix=".tmp", dir=self.path.parent
                )
            except OSError:
                raise AuthError("state_write_failed") from None
            tmp = Path(tmp_name)
            try:
                os.fchmod(fd, 0o600)
                handle = os.fdopen(fd, "w", encoding="utf-8")
                fd = -1  # fdopen owns the descriptor from here on
                with handle:
                    handle.write(
                        json.dumps(raw, ensure_ascii=False, separators=(",", ":"), sort_keys=True)
                        + "\n"
                    )
                    handle.flush()
                    os.fsync(handle.fileno())
                os.replace(tmp, self.path)
                os.chmod(self.path, 0o600)
            except OSError:
                raise AuthError("state_write_failed") from None
            finally:
                if fd >= 0:
                    with suppress(OSError):
                        os.close(fd)
                with suppress(OSError):
                    tmp.unlink(missing_ok=True)

    # -- validation helpers --------------------------------------------------

    @staticmethod
    def _token(obj: Any, key: str = "token") -> str:
        """Return a bounded, control-free string token or an empty string."""
        if isinstance(obj, dict):
            value = obj.get(key)
            if isinstance(value, str) and _SAFE_TOKEN.fullmatch(value):
                return value
        return ""

    @classmethod
    def _text(cls, obj: Any, key: str) -> str:
        value = obj.get(key) if isinstance(obj, dict) else None
        return value if isinstance(value, str) and _SAFE_TEXT.fullmatch(value) else ""

    @classmethod
    def _device_pair(cls, obj: Any) -> dict[str, str]:
        access = cls._token(obj, "access_token")
        refresh = cls._token(obj, "refresh_token")
        return {"access_token": access, "refresh_token": refresh} if access and refresh else {}

    @classmethod
    def _vm_pair(cls, obj: Any) -> dict[str, str]:
        vm_id = cls._text(obj, "vm_id")
        token = cls._token(obj, "vm_auth_token")
        return {"vm_id": vm_id, "vm_auth_token": token} if vm_id and token else {}

    @staticmethod
    def _node(obj: Any) -> str:
        return obj if isinstance(obj, str) and _NODE_ID.fullmatch(obj) else ""

    @staticmethod
    def _payload(obj: dict[str, Any]) -> dict[str, Any]:
        inner = obj.get("payload")
        return inner if isinstance(inner, dict) else obj

    @staticmethod
    def _refresh_suffix(value: str) -> str:
        """Strip an existing scheme prefix without ever doubling it."""
        if value.startswith("hatch_refresh:"):
            value = value.split(":", 1)[1]
        return value if _SAFE_TOKEN.fullmatch(value) else ""

    @classmethod
    def _select_vm(cls, vm_list: Any, previous: dict[str, str]) -> dict[str, str]:
        """Prefer the assigned VM, but never persist a stale auth token.

        A candidate whose token equals the saved one cannot repair an expired
        VM credential, so it is skipped even when its id matches. If the old VM
        is gone, the first fresh assigned VM is used as a best-effort fallback.
        """
        if not isinstance(vm_list, list):
            return {}
        wanted = previous.get("vm_id", "")
        stale = previous.get("vm_auth_token", "")
        fallback: dict[str, str] = {}
        for item in vm_list:
            pair = cls._vm_pair(item)
            if not pair or pair["vm_auth_token"] == stale:
                continue
            if wanted and pair["vm_id"] == wanted:
                return pair
            if not fallback:
                fallback = pair
        return fallback

    # -- HTTP ----------------------------------------------------------------

    @staticmethod
    def _http_kwargs(
        bearer: str | None,
        body: dict[str, Any] | None,
        url: str = "",
    ) -> dict[str, Any]:
        headers = {"X-API-Version": API_VERSION, "Accept": "application/json"}
        if bearer:
            headers["Authorization"] = "Bearer " + bearer
        # gadgets.muse.ai issues SDK tokens to a signed-in browser session and
        # rejects same-origin requests without these headers/cookies.
        if url.startswith("https://gadgets.muse.ai/"):
            from ..engines.noise import load_cookies  # noqa: PLC0415

            cookie_path = Path.home() / ".config" / "muse-cli" / "cookies.txt"
            headers.update({
                "Origin": "https://gadgets.muse.ai",
                "Referer": "https://gadgets.muse.ai/",
                "Sec-Fetch-Site": "same-origin",
                "Sec-Fetch-Mode": "cors",
                "Sec-Fetch-Dest": "empty",
            })
            if cookie_path.is_file():
                headers["Cookie"] = load_cookies(cookie_path)
        kwargs: dict[str, Any] = {"headers": headers, "timeout": 25.0}
        if body is not None:
            kwargs["json"] = body
        return kwargs

    def _request(
        self,
        method: str,
        url: str,
        *,
        bearer: str | None = None,
        body: dict[str, Any] | None = None,
        timeout: float | None = None,
        failure: str = "request_failed",
    ) -> dict[str, Any]:
        """One HTTP call; errors are fixed codes, never response text."""
        rq = self._rq
        if rq is None:
            from curl_cffi import requests as rq  # noqa: PLC0415 - optional dependency

        kwargs = self._http_kwargs(bearer, body, url)
        kwargs["timeout"] = self.timeout if timeout is None else timeout
        # Only the real client needs a Chrome fingerprint; injected fakes keep
        # their own (possibly narrow) signatures.
        if type(rq).__module__.startswith("curl_cffi"):
            kwargs["impersonate"] = "chrome"
        try:
            response = getattr(rq, method.lower())(url, **kwargs)
        except Exception as exc:  # noqa: BLE001 - a client error may quote the bearer token
            log.warning("device auth %s failed: %s", failure, type(exc).__name__)
            raise AuthError(failure) from None
        status = getattr(response, "status_code", None)
        if status not in (200, 201):
            log.warning("device auth %s status=%s", failure, status if isinstance(status, int) else "?")
            raise AuthError(failure)
        try:
            payload = response.json()
        except Exception:  # noqa: BLE001 - a body may contain a token value
            raise AuthError(failure) from None
        if not isinstance(payload, dict):
            raise AuthError(failure)
        return payload

    # -- enrolment steps -----------------------------------------------------

    def _sdk_token(self, agent: dict[str, Any]) -> dict[str, Any]:
        token = self._token(agent, "sdk_token")
        if token.startswith("mgst_"):
            return agent
        listed = self._request("GET", SDK_TOKENS_URL, failure="sdk_tokens_unavailable")
        tokens = listed.get("tokens")
        existing = ""
        token_id = ""
        if isinstance(tokens, list):
            for item in tokens:
                candidate = self._token(item)
                if candidate.startswith("mgst_"):
                    existing, token_id = candidate, self._text(item, "id")
                    break
        if not existing:
            issued = self._request(
                "POST", SDK_TOKENS_URL,
                body={"label": SDK_LABEL, "termsVersion": SDK_TERMS_VERSION},
                failure="sdk_issue_failed",
            )
            existing = self._token(issued)
            token_id = self._text(issued.get("sdkToken"), "id")
            if not existing.startswith("mgst_"):
                raise AuthError("sdk_issue_failed")
        agent = {**agent, "sdk_token": existing, "sdk_token_id": token_id}
        self._write(agent)
        return agent

    def _browser_start(self, agent: dict[str, Any], contact: str) -> dict[str, Any]:
        device_id = secrets.token_hex(16)
        waterfall_id = secrets.token_hex(16)
        params = {"device_id": device_id, "waterfall_id": waterfall_id}
        started = self._request(
            "POST",
            AUTH_ROOT + "/hatch/auth/start",
            body=params,
            failure="auth_start_failed",
        )
        access_token = self._token(started, "access_token")
        if not access_token:
            raise AuthError("auth_start_failed")
        # login_options is a required step in the reference flow; its result is
        # not needed here, but skipping it leaves some accounts at send_otp.
        self._request(
            "POST",
            AUTH_ROOT + "/hatch/auth/login_options",
            bearer=access_token,
            body=params,
            failure="login_options_failed",
        )
        sent = self._request(
            "POST",
            AUTH_ROOT + "/hatch/auth/send_otp",
            bearer=access_token,
            body={**params, "contact_point": contact},
            failure="send_otp_failed",
        )
        auth_state = self._token(sent, "auth_state")
        if not auth_state:
            raise AuthError("send_otp_failed")
        pending = {
            "device_id": device_id,
            "waterfall_id": waterfall_id,
            "access_token": access_token,
            "auth_state": auth_state,
            "created_at": time.time(),
        }
        agent = {**agent, "pending": pending}
        self._write(agent)
        return agent

    def _confirm(
        self, agent: dict[str, Any], code: str
    ) -> dict[str, Any]:
        pending = agent.get("pending")
        if not isinstance(pending, dict):
            raise AuthError("login_not_started")
        auth_state = self._token(pending, "auth_state")
        device_id = self._text(pending, "device_id")
        waterfall_id = self._text(pending, "waterfall_id")
        access_token = self._token(pending, "access_token")
        if not (auth_state and device_id and waterfall_id and access_token):
            raise AuthError("login_not_started")
        params = {
            "device_id": device_id,
            "waterfall_id": waterfall_id,
            "auth_state": auth_state,
            "otp_code": code,
            "supports_account_selection": True,
        }
        confirmed = self._request(
            "POST",
            AUTH_ROOT + "/hatch/auth/confirm_otp",
            bearer=access_token,
            body=params,
            failure="confirm_otp_failed",
        )
        if (
            confirmed.get("account_selection_required")
            or confirmed.get("two_factor_required")
            or confirmed.get("checkpoint_required")
            or confirmed.get("requires_birthday")
            or confirmed.get("requires_name")
        ):
            raise AuthError("additional_auth_required")
        abra_token = self._token(confirmed, "abra_access_token")
        if not abra_token:
            raise AuthError("confirm_otp_failed")
        node_id = self._node(agent.get("node_id"))
        if not node_id:
            node_id = _NODE_PREFIX + secrets.token_hex(6)
            agent["node_id"] = node_id
        sdk_token = self._token(agent, "sdk_token")
        if not sdk_token:
            raise AuthError("sdk_issue_failed")
        minted = self._request(
            "POST",
            DEVICE_ROOT + "/device_token/mint",
            bearer=abra_token,
            body={"device_id": node_id, "sdk_token": sdk_token},
            failure="mint_failed",
        )
        pair = self._device_pair(self._payload(minted))
        if not pair:
            raise AuthError("mint_failed")
        # Fetch before committing: a failed fetch must not leave a half-enrolled
        # state that a consumed OTP can never repair.
        fetched = self._request(
            "GET",
            DEVICE_ROOT + "/fetch_vms",
            bearer=pair["access_token"],
            failure="fetch_vms_failed",
        )
        vm = self._select_vm(fetched.get("vm_list"), {})
        if not vm:
            raise AuthError("fetch_vms_failed")
        updated = dict(agent)
        updated["device"] = pair
        updated["vm"] = vm
        updated.pop("pending", None)
        self._write(updated)
        return updated

    def refresh(self) -> dict[str, Any]:
        """Renew an expired device token pair and its VM auth token.

        Uses the same upstream endpoints as the browser device flow. The whole
        read/HTTP/compare/write cycle holds the state lock: a concurrent daemon
        and CLI refresh cannot double-spend a single-use token or interleave
        writes. A post-request comparison detects any out-of-band change before
        committing. Failures keep the previous state untouched and raise a
        fixed error code; token values are never logged or returned.
        """
        with self._state_lock():
            agent = self._agent()
            old_pair = self._device_pair(agent.get("device"))
            old_vm = self._vm_pair(agent.get("vm"))
            sdk_token = self._token(agent, "sdk_token")
            node_id = self._node(agent.get("node_id"))
            if not (old_pair and sdk_token and node_id):
                raise AuthError("not_enrolled")
            refresh_token = self._refresh_suffix(old_pair["refresh_token"])
            if not refresh_token:
                raise AuthError("not_enrolled")

            # Upstream saves some refresh tokens already prefixed; normalise so
            # the wire header never carries a doubled "hatch_refresh:" scheme.
            refreshed = self._request(
                "POST",
                DEVICE_ROOT + "/device_token/refresh",
                bearer="hatch_refresh:" + refresh_token,
                body={"device_id": node_id, "sdk_token": sdk_token},
                failure="refresh_failed",
            )
            pair = self._device_pair(self._payload(refreshed))
            # A refresh token is single use: a response without a replacement
            # pair -- or an unchanged pair -- must fail cleanly, otherwise the
            # next refresh would reuse a spent token.
            if not pair:
                raise AuthError("refresh_failed")
            if (
                pair["access_token"] == old_pair["access_token"]
                and self._refresh_suffix(pair["refresh_token"])
                == self._refresh_suffix(old_pair["refresh_token"])
            ):
                raise AuthError("refresh_failed")

            fetched = self._request(
                "GET", DEVICE_ROOT + "/fetch_vms",
                bearer=pair["access_token"], failure="fetch_vms_failed",
            )
            vm = self._select_vm(fetched.get("vm_list"), old_vm)
            if not vm:
                raise AuthError("fetch_vms_failed")

            # Compare-and-swap: another writer may have changed the pair while
            # the two HTTP calls were in flight. Never overwrite its result.
            current = self._agent()
            if (
                self._device_pair(current.get("device")) != old_pair
                or self._vm_pair(current.get("vm")) != old_vm
            ):
                raise AuthError("refresh_conflict")
            updated = dict(current)
            updated["device"] = pair
            updated["vm"] = vm
            self._write(updated)
            return {
                "status": "refreshed",
                "enrolled": True,
                "message": "device token refreshed",
            }

    # -- public surface ------------------------------------------------------

    async def enroll(self, contact: str | None = None, otp: str | None = None) -> dict[str, Any]:
        """Send a verification code, or confirm one when ``otp`` is supplied.

        Returns a fixed, secret-free status dict. Values never leave this
        object: the daemon reads credentials directly from the private file.
        """
        with self._state_lock():
            agent = self._agent()
            if otp is not None:
                code = normalize_otp(otp)
                self._confirm(agent, code)
                return {"status": "enrolled", "enrolled": True, "message": "device enrolled"}
            if not isinstance(contact, str) or not _SAFE_CONTACT.match(contact.strip()):
                raise AuthError("invalid_contact")
            if self._vm_pair(agent.get("vm")) and self._device_pair(agent.get("device")):
                return {"status": "already_enrolled", "enrolled": True, "message": "already enrolled"}
            agent = self._sdk_token(agent)
            self._browser_start(agent, contact.strip())
            return {
                "status": "code_sent",
                "enrolled": False,
                "message": "verification code sent; confirm with --otp",
            }

    def status(self) -> dict[str, Any]:
        """Report enrolment flags only -- no token, id, contact or OTP value."""
        agent = self._agent()
        pending = agent.get("pending")
        return {
            "enrolled": bool(self._vm_pair(agent.get("vm")) and self._device_pair(agent.get("device"))),
            "sdk_token_ready": bool(self._token(agent, "sdk_token")),
            "device_pair_ready": bool(self._device_pair(agent.get("device"))),
            "vm_ready": bool(self._vm_pair(agent.get("vm"))),
            "code_pending": isinstance(pending, dict) and bool(self._token(pending, "auth_state")),
        }

    def vm_credentials(self) -> dict[str, str]:
        """Return a private copy of the VM credentials for the transport."""
        pair = self._vm_pair(self._agent().get("vm"))
        if not pair:
            raise AuthError("not_enrolled")
        return pair

    def node_id(self) -> str:
        node_id = self._node(self._agent().get("node_id"))
        if not node_id:
            raise AuthError("not_enrolled")
        return node_id


__all__ = ["AuthError", "DeviceAuth", "normalize_otp"]
