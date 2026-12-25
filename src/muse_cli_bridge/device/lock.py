"""0600 pid/node lock for the in-process device daemon.

The pro TUI's bridge child owns one ``DeviceLink``. A second link with the same
node id would register twice and could execute the same invoke twice, so a
small lock file guards startup. The lock is advisory (flock) and carries the
owner's pid and node id; a stale pid after a crash is replaced. Nothing here
kills a process: a live owner simply makes this instance skip the daemon.
"""

from __future__ import annotations

import fcntl
import json
import os
from pathlib import Path
from typing import Any

DEFAULT_DEVICE_LOCK_PATH: Path = Path.home() / ".config" / "muse-cli-bridge" / "device-daemon.lock"


class DeviceDaemonLock:
    """Hold a private lock file while this process runs the device link."""

    def __init__(self, path: Path | str | None = None, *, node_id: str = "") -> None:
        self.path = Path(path) if path is not None else DEFAULT_DEVICE_LOCK_PATH
        self.node_id = str(node_id)
        self._fd: int | None = None

    @staticmethod
    def _alive(pid: Any) -> bool:
        if isinstance(pid, bool) or not isinstance(pid, int) or pid <= 0:
            return False
        try:
            os.kill(pid, 0)
        except ProcessLookupError:
            return False
        except (PermissionError, OSError):
            return True  # the process exists; we simply cannot signal it
        return True

    @staticmethod
    def _read(path: Path) -> dict[str, Any]:
        try:
            data = json.loads(path.read_text(encoding="utf-8"))
        except (OSError, UnicodeError, ValueError):
            return {}
        return data if isinstance(data, dict) else {}

    @classmethod
    def running(cls, path: Path | str | None = None) -> bool:
        """True when a lock file names a live daemon process."""
        target = Path(path) if path is not None else DEFAULT_DEVICE_LOCK_PATH
        return cls._alive(cls._read(target).get("pid"))

    def acquire(self) -> bool:
        """Claim the lock, replacing a stale pid; never kill another process."""
        fd: int | None = None
        try:
            self.path.parent.mkdir(parents=True, exist_ok=True, mode=0o700)
            fd = os.open(self.path, os.O_RDWR | os.O_CREAT, 0o600)
            os.fchmod(fd, 0o600)
            try:
                fcntl.flock(fd, fcntl.LOCK_EX | fcntl.LOCK_NB)
            except OSError:
                return False  # another daemon holds the lock
            owner = self._read(self.path).get("pid")
            if self._alive(owner) and owner != os.getpid():
                return False
            os.ftruncate(fd, 0)
            os.lseek(fd, 0, os.SEEK_SET)
            record = {"pid": os.getpid(), "node_id": self.node_id}
            os.write(fd, json.dumps(record, separators=(",", ":")).encode("utf-8"))
            os.fsync(fd)
            self._fd = fd
            return True
        except OSError:
            # Lock files are best effort: fail soft, never break the TUI.
            return False
        finally:
            if fd is not None and self._fd is not fd:
                try:
                    os.close(fd)
                except OSError:
                    pass

    def release(self) -> None:
        fd = self._fd
        self._fd = None
        if fd is None:
            return
        try:
            os.ftruncate(fd, 0)
            os.fsync(fd)
            fcntl.flock(fd, fcntl.LOCK_UN)
        except OSError:
            pass
        finally:
            os.close(fd)


__all__ = ["DEFAULT_DEVICE_LOCK_PATH", "DeviceDaemonLock"]
