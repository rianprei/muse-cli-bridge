"""Device-local registration for the bridge (Task 10).

A *device* here is an opaque, locally generated id stored in a private ``0600``
JSON file. Registering grants no gateway capability by itself: it records the
user's explicit, local decision to let this machine edit local files. The bridge
never reads a credential, contacts the gateway or spawns a subprocess for this,
so the whole operation is offline and secret-free.

The security boundary is the ``confirm`` flag. :meth:`DeviceManager.register`
with ``confirm=False`` (the default, i.e. a bare ``device register``) is a strict
no-op: it writes nothing, calls no registrar and starts no child process. Only
``confirm=True`` — wired to the CLI's ``--yes`` — persists state.
"""

from __future__ import annotations

import inspect
import json
import os
import re
import time
import uuid
from collections.abc import Callable
from contextlib import suppress
from pathlib import Path
from typing import Any

DEFAULT_DEVICE_STATE_PATH: Path = Path.home() / ".config" / "muse-cli-bridge" / "device.json"

# Fixed, content-free metadata. An approval mode is recorded so a device cannot
# silently change the trust posture; the bridge's real gate still applies to
# every mutating action (see ``workflow.APPROVAL_POLICY``).
_APPROVAL_MODE = "on-request"
_CAPABILITIES: tuple[str, ...] = ("local_files",)
_SAFE_DEVICE_ID = re.compile(r"dev-[A-Za-z0-9_-]{4,64}\Z")

Registrar = Callable[[], Any]


def _default_registrar() -> str:
    """Generate an opaque id. No hostname, MAC, credential or network access."""
    return f"dev-{uuid.uuid4().hex[:12]}"


class DeviceManager:
    """Read and (with explicit confirmation) write the local device state."""

    def __init__(self, path: Path, *, registrar: Registrar | None = None) -> None:
        self.path = Path(path)
        self._registrar = registrar if registrar is not None else _default_registrar

    # -- persistence ----------------------------------------------------------

    @staticmethod
    def _unregistered() -> dict[str, Any]:
        return {
            "registered": False,
            "device_id": None,
            "capabilities": list(_CAPABILITIES),
            "approval_mode": _APPROVAL_MODE,
            "registered_at": None,
        }

    def _read(self) -> dict[str, Any]:
        """Return a validated, secret-free view; never echo raw file fields."""
        try:
            data = json.loads(self.path.read_text(encoding="utf-8"))
        except (OSError, UnicodeError, ValueError):
            return self._unregistered()
        if not isinstance(data, dict) or data.get("registered") is not True:
            return self._unregistered()
        device_id = data.get("device_id")
        if not isinstance(device_id, str) or not _SAFE_DEVICE_ID.match(device_id):
            return self._unregistered()
        registered_at = data.get("registered_at")
        if isinstance(registered_at, bool) or not isinstance(registered_at, (int, float)):
            registered_at = None
        return {
            "registered": True,
            "device_id": device_id,
            "capabilities": list(_CAPABILITIES),
            "approval_mode": _APPROVAL_MODE,
            "registered_at": registered_at,
        }

    def _write(self, record: dict[str, Any]) -> None:
        """Atomically merge the local record into the state file, mode 0600.

        The same private file also holds the real device enrolment
        (``agent`` section) written by ``DeviceAuth``. Overwriting the whole
        file here silently destroyed a working pairing, so unrelated sections
        are preserved and only the keys of ``record`` are replaced.
        """
        existing: dict[str, Any] = {}
        try:
            parsed = json.loads(self.path.read_text(encoding="utf-8"))
            if isinstance(parsed, dict):
                existing = parsed
        except (OSError, UnicodeError, ValueError):
            existing = {}
        merged = {**existing, **record}
        self.path.parent.mkdir(parents=True, exist_ok=True, mode=0o700)
        tmp = self.path.with_name(self.path.name + ".tmp")
        fd = os.open(tmp, os.O_WRONLY | os.O_CREAT | os.O_TRUNC, 0o600)
        try:
            os.fchmod(fd, 0o600)
            handle = os.fdopen(fd, "w", encoding="utf-8")
        except BaseException:
            os.close(fd)  # fdopen did not take ownership yet
            with suppress(OSError):
                tmp.unlink()
            raise
        with handle:
            handle.write(
                json.dumps(
                    merged, ensure_ascii=False, separators=(",", ":"), sort_keys=True
                )
                + "\n"
            )
            handle.flush()
            os.fsync(handle.fileno())
        os.replace(tmp, self.path)
        os.chmod(self.path, 0o600)

    # -- public surface -------------------------------------------------------

    def status(self) -> dict[str, Any]:
        """Report the current local device state without writing anything.

        The approval posture lives in the private ``approval.json`` managed by
        ``device tools``; a legacy constant here used to make ``device status``
        lie (``on-request`` while the daemon actually ran in ``auto``).
        """
        state = self._read()
        try:
            from .device.tools import APPROVAL_MODES, load_approval_mode

            mode = load_approval_mode()
            state["approval_mode"] = (
                mode if mode in APPROVAL_MODES else _APPROVAL_MODE
            )
        except Exception:  # noqa: BLE001 - status never fails on a config error
            state["approval_mode"] = _APPROVAL_MODE
        return state

    async def register(self, *, confirm: bool = False) -> dict[str, Any]:
        """Register the local device, but only when ``confirm`` is explicitly True.

        The flag is checked with ``is True`` so a truthy non-bool cannot slip
        through. On the default path nothing is written and no collaborator is
        called; the returned dict is always secret-free.
        """
        current = self.status()
        if confirm is not True:
            return {
                "status": "confirmation_required",
                "registered": current["registered"],
                "device_id": None,
                "capabilities": list(_CAPABILITIES),
                "approval_mode": _APPROVAL_MODE,
            }
        if current["registered"]:
            return {"status": "already_registered", **current}

        try:
            device_id = self._registrar()
            if inspect.isawaitable(device_id):
                device_id = await device_id
        except Exception:  # noqa: BLE001 - exception text may carry a secret
            return {"status": "registration_failed", **self._unregistered()}
        if not isinstance(device_id, str) or not _SAFE_DEVICE_ID.match(device_id):
            return {"status": "registration_failed", **self._unregistered()}

        record = {
            "registered": True,
            "device_id": device_id,
            "capabilities": list(_CAPABILITIES),
            "approval_mode": _APPROVAL_MODE,
            "registered_at": time.time(),
        }
        try:
            self._write(record)
        except OSError:  # noqa: BLE001 - never surface a path or an OS detail
            return {"status": "registration_failed", **self._unregistered()}
        return {"status": "registered", **record}


__all__ = ["DEFAULT_DEVICE_STATE_PATH", "DeviceManager"]
