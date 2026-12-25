"""Local recurring automations persisted as a 0600 JSONL file.

An automation stores a private command on disk, but *never* returns that raw
command in ``add``/``list``/``run_due`` results: responses carry only a digest
and a length. Every execution is audited to an :class:`~muse_cli_bridge.workflow.EventLog`
with a secret-free payload. All work is offline; no command is spawned by the
store itself (an injected ``runner`` may be supplied by a caller).
"""

from __future__ import annotations

import hashlib
import json
import math
import os
import re
import time
from collections.abc import Callable
from contextlib import suppress
from pathlib import Path
from typing import Any

from .sanitize import sanitize
from .tools import Hooks
from .workflow import EventLog

_SAFE_NAME = re.compile(r"[a-z][a-z0-9_.-]*\Z")
_MAX_COMMAND_BYTES = 8192


def _finite_number(value: Any) -> float | None:
    """Return a finite float, or None for bools/non-numbers/nan/inf."""
    if isinstance(value, bool) or not isinstance(value, (int, float)):
        return None
    return float(value) if math.isfinite(value) else None


class AutomationStore:
    """CRUD + due-run semantics for local automations."""

    def __init__(
        self,
        path: Path,
        *,
        event_log: EventLog | None = None,
        hooks: Hooks | None = None,
        runner: Callable[[dict[str, Any]], Any] | None = None,
    ) -> None:
        self.path = Path(path)
        self.event_log = event_log
        self.hooks = hooks
        self.runner = runner if runner is not None else (lambda record: {"ok": True})
        self._counter = 0

    # -- persistence ----------------------------------------------------------

    def _read(self) -> list[dict[str, Any]]:
        records: list[dict[str, Any]] = []
        try:
            lines = self.path.read_text(encoding="utf-8").splitlines()
        except (OSError, UnicodeError):
            return records
        for line in lines:
            try:
                item = json.loads(line)
            except ValueError:
                continue
            if not isinstance(item, dict):
                continue
            if isinstance(item.get("id"), str) and isinstance(item.get("name"), str):
                records.append(item)
        return records

    def _append(self, record: dict[str, Any]) -> None:
        self.path.parent.mkdir(parents=True, exist_ok=True, mode=0o700)
        fd = os.open(self.path, os.O_WRONLY | os.O_CREAT | os.O_APPEND, 0o600)
        try:
            os.fchmod(fd, 0o600)
            handle = os.fdopen(fd, "a", encoding="utf-8")
        except BaseException:
            os.close(fd)  # fdopen did not take ownership yet
            raise
        with handle:
            handle.write(json.dumps(record, ensure_ascii=False, separators=(",", ":")) + "\n")

    def _write_all(self, records: list[dict[str, Any]]) -> None:
        """Atomically rewrite the JSONL file, preserving 0600 permissions."""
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
            for record in records:
                handle.write(
                    json.dumps(record, ensure_ascii=False, separators=(",", ":")) + "\n"
                )
            handle.flush()
            os.fsync(handle.fileno())
        os.replace(tmp, self.path)
        os.chmod(self.path, 0o600)

    @staticmethod
    def _summary(record: dict[str, Any]) -> dict[str, Any]:
        """Secret-free view: no raw command, only a digest and a length."""
        command = record.get("command") if isinstance(record.get("command"), str) else ""
        raw = command.encode("utf-8")
        return {
            "id": record["id"],
            "name": record["name"],
            "due_at": record.get("due_at"),
            "interval": record.get("interval"),
            "enabled": bool(record.get("enabled", True)),
            "command_chars": len(raw),
            "command_sha256": hashlib.sha256(raw).hexdigest()[:12],
        }

    # -- audit ----------------------------------------------------------------

    def _audit(self, kind: str, payload: dict[str, Any]) -> None:
        log = self.event_log
        if log is None:
            log = EventLog(self.path.parent / "events.jsonl")
            self.event_log = log
        log.append(kind, payload=sanitize(payload))

    # -- public surface -------------------------------------------------------

    def add(
        self,
        name: str,
        command: str,
        *,
        due_at: float | None = None,
        interval: float | None = None,
        enabled: bool = True,
    ) -> dict[str, Any]:
        """Store one automation and return its secret-free summary."""
        if not isinstance(name, str) or not _SAFE_NAME.match(name):
            raise ValueError("invalid automation name")
        if not isinstance(command, str) or not command:
            raise ValueError("invalid automation command")
        if len(command.encode("utf-8")) > _MAX_COMMAND_BYTES:
            raise ValueError("automation command too large")

        when = _finite_number(due_at)
        if when is None:
            when = time.time()
        every = _finite_number(interval)
        if every is not None and every < 0:
            raise ValueError("invalid automation interval")

        self._counter = max(self._counter, len(self._read()))
        self._counter += 1
        record: dict[str, Any] = {
            "id": f"auto-{self._counter}",
            "name": name,
            "command": command,
            "due_at": when,
            "interval": every,
            "enabled": bool(enabled),
        }
        self._append(record)
        return self._summary(record)

    def list(self) -> list[dict[str, Any]]:
        """Return secret-free summaries of every stored automation."""
        return [self._summary(record) for record in self._read()]

    async def run_due(self, now: float | None = None) -> list[dict[str, Any]]:
        """Run and re-schedule due automations, auditing each execution."""
        current = _finite_number(now)
        if current is None:
            current = time.time()

        records = self._read()
        executed: list[dict[str, Any]] = []
        for record in records:
            if not record.get("enabled"):
                continue
            due = _finite_number(record.get("due_at"))
            if due is None or due > current:
                continue

            summary = {"automation_id": record["id"], "name": record["name"]}
            self._audit("automation.started", summary)
            try:
                self.runner(record)
                status = "ok"
            except Exception:
                # Never record exception text: it may carry credentials.
                status = "error"
            self._audit("automation.completed", {**summary, "status": status})
            if self.hooks is not None:
                await self.hooks.emit(
                    "automation.completed", {**summary, "status": status}
                )

            every = _finite_number(record.get("interval"))
            if every is not None and every > 0:
                record["due_at"] = current + every
            else:
                record["enabled"] = False
            executed.append({**self._summary(record), "status": status})

        if executed:
            self._write_all(records)
        return executed


__all__ = ["AutomationStore"]
