"""Dots-style activity timeline + autonomy config for the device bridge.

Persisted, content-light state (no tool arguments, no secrets):
- activity.jsonl: append-only timeline events per task/invoke id.
- autonomy.json: paused / proactive_read_only / local_opt_in /
  approval_instructions, operator-controlled, fail-closed defaults
  (paused=False, proactive_read_only=True, local_opt_in=True because
  installing/running the bridge is the opt-in; it can be revoked).
Corrections are timeline events attached to a task id.
"""

from __future__ import annotations

import json
import os
import threading
import time
from pathlib import Path
from typing import Any

MAX_EVENTS_READ = 500
MAX_CORRECTION_CHARS = 2000
MAX_INSTRUCTIONS_CHARS = 4000


def _default_dir() -> Path:
    override = os.environ.get("MUSE_BRIDGE_ACTIVITY_DIR", "").strip()
    if override:
        return Path(override).expanduser()
    return Path(os.path.expanduser("~")) / ".config" / "muse-cli-bridge"


class ActivityStore:
    def __init__(self, directory: Path | str | None = None) -> None:
        self.dir = Path(directory).expanduser() if directory else _default_dir()
        self._lock = threading.RLock()

    @property
    def timeline_path(self) -> Path:
        return self.dir / "activity.jsonl"

    @property
    def autonomy_path(self) -> Path:
        return self.dir / "autonomy.json"

    def _ensure_dir(self) -> None:
        self.dir.mkdir(parents=True, exist_ok=True)
        try:
            os.chmod(self.dir, 0o700)
        except OSError:
            pass

    # -- timeline ---------------------------------------------------------
    def record(self, task_id: str, kind: str, *, command: str = "", status: str = "", text: str = "") -> None:
        event: dict[str, Any] = {
            "ts": round(time.time(), 3),
            "task_id": str(task_id)[:256],
            "kind": str(kind)[:64],
        }
        if command:
            event["command"] = str(command)[:128]
        if status:
            event["status"] = str(status)[:64]
        if text:
            event["text"] = str(text)[:MAX_CORRECTION_CHARS]
        with self._lock:
            try:
                self._ensure_dir()
                fd = os.open(self.timeline_path, os.O_WRONLY | os.O_CREAT | os.O_APPEND, 0o600)
                try:
                    os.write(fd, (json.dumps(event, ensure_ascii=False) + "\n").encode())
                finally:
                    os.close(fd)
            except OSError:
                pass  # timeline must never break a tool call

    def timeline(self, task_id: str | None = None, limit: int = 100) -> list[dict[str, Any]]:
        limit = max(1, min(MAX_EVENTS_READ, int(limit or 100)))
        events: list[dict[str, Any]] = []
        with self._lock:
            try:
                lines = self.timeline_path.read_text(encoding="utf-8", errors="replace").splitlines()
            except OSError:
                return []
        for line in lines[-MAX_EVENTS_READ * 4:]:
            try:
                event = json.loads(line)
            except ValueError:
                continue
            if not isinstance(event, dict):
                continue
            if task_id and event.get("task_id") != task_id:
                continue
            events.append(event)
        return events[-limit:]

    def correct(self, task_id: str, text: str) -> dict[str, Any]:
        text = str(text or "").strip()[:MAX_CORRECTION_CHARS]
        if not task_id or not text:
            raise ValueError("invalid_correction")
        self.record(task_id, "correction", text=text)
        return {"task_id": task_id, "correction": text}

    # -- autonomy config ----------------------------------------------------
    def config(self) -> dict[str, Any]:
        cfg: dict[str, Any] = {
            "paused": False,
            "proactive_read_only": True,
            "local_opt_in": True,
            "approval_instructions": "",
        }
        with self._lock:
            try:
                raw = json.loads(self.autonomy_path.read_text(encoding="utf-8"))
            except (OSError, ValueError):
                return cfg
        if isinstance(raw, dict):
            for key in ("paused", "proactive_read_only", "local_opt_in"):
                if isinstance(raw.get(key), bool):
                    cfg[key] = raw[key]
            if isinstance(raw.get("approval_instructions"), str):
                cfg["approval_instructions"] = raw["approval_instructions"][:MAX_INSTRUCTIONS_CHARS]
        return cfg

    def update_config(self, **changes: Any) -> dict[str, Any]:
        cfg = self.config()
        for key in ("paused", "proactive_read_only", "local_opt_in"):
            if key in changes:
                if not isinstance(changes[key], bool):
                    raise ValueError("invalid_autonomy")
                cfg[key] = changes[key]
        if "approval_instructions" in changes:
            if not isinstance(changes["approval_instructions"], str):
                raise ValueError("invalid_autonomy")
            cfg["approval_instructions"] = changes["approval_instructions"][:MAX_INSTRUCTIONS_CHARS]
        with self._lock:
            self._ensure_dir()
            tmp = self.autonomy_path.with_suffix(".tmp")
            fd = os.open(tmp, os.O_WRONLY | os.O_CREAT | os.O_TRUNC, 0o600)
            try:
                os.write(fd, json.dumps(cfg, ensure_ascii=False).encode())
            finally:
                os.close(fd)
            os.replace(tmp, self.autonomy_path)
        return cfg
