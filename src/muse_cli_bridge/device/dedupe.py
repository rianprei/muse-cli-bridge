"""Bounded, durable dedupe journal for completed mutating invokes.

The in-memory caches in :class:`~muse_cli_bridge.device.link.DeviceLink` only
cover one process. A replay of a mutating invoke id after a daemon restart
must still be answered without executing the command again, so ids are also
appended to a private 0600 JSON file with a hard cap. No parameter, result or
credential value is ever stored -- ids only.
"""

from __future__ import annotations

import fcntl
import json
import os
import tempfile
from collections import OrderedDict
from contextlib import suppress
from pathlib import Path

DEFAULT_DEDUPE_PATH: Path = Path.home() / ".config" / "muse-cli-bridge" / "device-dedupe.json"
MAX_DEDUPE_IDS = 4096
_MAX_ID_CHARS = 256


class DedupeJournal:
    """Append-only (bounded) set of already-completed mutating invoke ids."""

    def __init__(self, path: Path | str | None = None, *, cap: int = MAX_DEDUPE_IDS) -> None:
        self.path = Path(path) if path is not None else DEFAULT_DEDUPE_PATH
        self.cap = max(1, int(cap))
        self._ids: OrderedDict[str, None] = OrderedDict()
        self._load()

    @staticmethod
    def _valid(invoke_id: object) -> bool:
        return isinstance(invoke_id, str) and 0 < len(invoke_id) <= _MAX_ID_CHARS

    def _load(self) -> None:
        try:
            data = json.loads(self.path.read_text(encoding="utf-8"))
        except (OSError, UnicodeError, ValueError):
            return
        ids = data.get("ids") if isinstance(data, dict) else None
        if not isinstance(ids, list):
            return
        for raw in ids[-self.cap :]:
            if self._valid(raw):
                self._ids[raw] = None

    def seen(self, invoke_id: object) -> bool:
        """True when this id was completed before (even in an older process)."""
        return self._valid(invoke_id) and invoke_id in self._ids

    def add(self, invoke_id: object) -> None:
        """Remember a completed mutating id and persist the bounded journal."""
        if not self._valid(invoke_id) or invoke_id in self._ids:
            return
        self._ids[invoke_id] = None
        while len(self._ids) > self.cap:
            self._ids.popitem(last=False)
        self._persist()

    def _persist(self) -> None:
        self.path.parent.mkdir(parents=True, exist_ok=True, mode=0o700)
        fd, tmp = tempfile.mkstemp(prefix=".dedupe-", suffix=".tmp", dir=self.path.parent)
        try:
            os.fchmod(fd, 0o600)
            fcntl.flock(fd, fcntl.LOCK_EX)
            with os.fdopen(fd, "w", encoding="utf-8") as handle:
                handle.write(
                    json.dumps({"ids": list(self._ids)}, ensure_ascii=False, separators=(",", ":"))
                )
                handle.flush()
                os.fsync(handle.fileno())
            os.replace(tmp, self.path)
            os.chmod(self.path, 0o600)
        except BaseException:
            with suppress(OSError):
                os.unlink(tmp)
            raise


__all__ = ["DEFAULT_DEDUPE_PATH", "DedupeJournal", "MAX_DEDUPE_IDS"]
