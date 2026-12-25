"""Append-only event log and plan/grill/goal workflow for the pro TUI.

The log is a JSON-lines file at ``~/.config/muse-cli-bridge/events.jsonl`` with
mode ``0600``. Each append re-scans the file under an exclusive ``flock`` so
``seq`` is monotonic even across instances and processes; credential-bearing
mapping keys are dropped by the shared :func:`~muse_cli_bridge.sanitize.sanitize`
filter. The workflow drives an ``Engine`` through ``chat(ChatRequest(...))``,
collects the streamed chunks and records only secret-free metadata as events.

Everything here is offline-safe: callers inject the engine and the log path.
"""

from __future__ import annotations

import asyncio
import fcntl
import hashlib
import json
import os
import re
import subprocess
import time
from contextlib import suppress
from pathlib import Path
from typing import Any

from .models import ChatRequest, Engine
from .sanitize import redact_text, sanitize

DEFAULT_EVENT_LOG_PATH: Path = (
    Path.home() / ".config" / "muse-cli-bridge" / "events.jsonl"
)
DEFAULT_MEMORY_DIR: Path = Path.home() / ".config" / "muse-cli-bridge" / "memory"
# Durable, 0600 approval inbox shared between the device daemon and the CLI
# `device approvals` / `device approve` commands. It holds the full (redacted)
# detail a human must see before granting a local action.
DEFAULT_APPROVAL_PATH: Path = (
    Path.home() / ".config" / "muse-cli-bridge" / "approvals.json"
)
MAX_PENDING_APPROVALS = 256

# A grant is only good for a short window. The device daemon waits at most
# 120 s for a decision, so five minutes leaves ample time to approve while
# ensuring an old approval cannot be replayed hours later.
APPROVAL_TTL_SECONDS = 300.0

# Default approval posture: a mutating action is queued as pending and must be
# explicitly granted before it is allowed to run.
APPROVAL_POLICY = "on-request"

# Worktree directory names are used verbatim as a path component and a branch
# suffix, so they are validated against this conservative pattern.
_SAFE_WORKTREE_NAME = re.compile(r"[A-Za-z0-9][A-Za-z0-9_-]*\Z")

# Upper bound on one serialised event line (and on a payload on its own).
MAX_PAYLOAD_BYTES = 64 * 1024

# Fixed, content-free reply used when an engine emits no text at all.
NO_TEXT_REPLY = "[workflow error: no text response]"


class PayloadTooLarge(ValueError):
    """An event payload or line exceeded ``MAX_PAYLOAD_BYTES``."""


_PLAN_SYSTEM = (
    "You are a meticulous planning assistant. Produce a concise, actionable "
    "plan with explicit steps and verification criteria. Do not ask questions."
)
_GRILL_SYSTEM = (
    "You are a rigorous reviewer. Stress-test the plan for gaps, risky "
    "assumptions, missing rollback and unclear success criteria. Be specific."
)
_GOAL_SYSTEM = (
    "You turn a short goal title into a concrete, measurable goal statement "
    "with a first next action. Keep it brief and do not ask questions."
)
_AGENT_SYSTEM = (
    "You are an autonomous background assistant. Carry out the request "
    "concisely and report the outcome. Do not ask questions."
)


def _encoded(value: Any) -> bytes:
    return json.dumps(value, ensure_ascii=False, separators=(",", ":"), default=str).encode(
        "utf-8"
    )


class EventLog:
    """Append-only JSONL event log with cross-writer monotonic sequence numbers."""

    def __init__(self, path: Path) -> None:
        self.path = Path(path)

    @staticmethod
    def _scan_last_seq(handle: Any) -> int:
        """Find the highest valid ``seq`` currently in an open log file."""
        handle.seek(0)
        last = 0
        for line in handle:
            try:
                item = json.loads(line)
            except ValueError:
                continue  # a torn/truncated line is not an event
            if not isinstance(item, dict):
                continue
            seq = item.get("seq")
            if isinstance(seq, int) and not isinstance(seq, bool):
                last = max(last, seq)
        return last

    def append(
        self,
        kind: str,
        session: str | None = None,
        payload: dict | None = None,
    ) -> dict:
        """Write one event and return exactly what was written."""
        if not isinstance(kind, str):
            raise ValueError("event kind must be a string")
        if len(kind.encode("utf-8")) > MAX_PAYLOAD_BYTES:
            raise PayloadTooLarge("event kind too large")
        if session is not None:
            if not isinstance(session, str):
                raise ValueError("event session must be a string")
            if len(session.encode("utf-8")) > MAX_PAYLOAD_BYTES:
                raise PayloadTooLarge("event session too large")
            session = redact_text(session, limit=MAX_PAYLOAD_BYTES)
        # Only mapping payloads can be key-filtered; never log an arbitrary
        # scalar/list that might itself be a credential.
        safe_payload = sanitize(payload if isinstance(payload, dict) else {})
        if len(_encoded(safe_payload)) > MAX_PAYLOAD_BYTES:
            raise PayloadTooLarge("event payload too large")

        self.path.parent.mkdir(parents=True, exist_ok=True, mode=0o700)
        fd = os.open(self.path, os.O_RDWR | os.O_CREAT, 0o600)
        try:
            os.fchmod(fd, 0o600)
            # The scan and the write must be one critical section: a cached
            # per-instance seq would collide with another writer/instance.
            fcntl.flock(fd, fcntl.LOCK_EX)
            # Binary mode gives real byte offsets, so a torn tail can be
            # quarantined instead of being fused with the next event.
            handle = os.fdopen(fd, "r+b")
        except BaseException:
            os.close(fd)
            raise
        with handle:
            seq = self._scan_last_seq(handle) + 1
            handle.seek(0, os.SEEK_END)
            if handle.tell():
                handle.seek(-1, os.SEEK_END)
                if handle.read(1) != b"\n":
                    # A crashed writer left a partial line. Terminate it so the
                    # new event stays a separate, replayable line.
                    handle.seek(0, os.SEEK_END)
                    handle.write(b"\n")
            # `ts` is wall-clock seconds (never a credential); the TUI maps it
            # to EventRow.ts and renders it next to the sequence number.
            event: dict[str, Any] = {
                "seq": seq,
                "ts": time.time(),
                "kind": kind,
                "payload": safe_payload,
            }
            if session is not None:
                event["session"] = session
            line_bytes = _encoded(event)
            if len(line_bytes) > MAX_PAYLOAD_BYTES:
                raise PayloadTooLarge("event too large")
            handle.seek(0, os.SEEK_END)
            handle.write(line_bytes + b"\n")
            handle.flush()
            os.fsync(handle.fileno())
        return event

    def replay(self, session: str | None = None, after_seq: int = 0) -> list[dict]:
        """Return events in sequence order, optionally filtered."""
        if isinstance(after_seq, bool) or not isinstance(after_seq, int):
            after_seq = 0
        events: list[dict] = []
        try:
            handle = self.path.open("r", encoding="utf-8")
        except OSError:
            return events
        with handle:
            for line in handle:
                try:
                    item = json.loads(line)
                except ValueError:
                    continue
                if not isinstance(item, dict):
                    continue
                seq = item.get("seq")
                if not isinstance(seq, int) or isinstance(seq, bool):
                    continue
                if seq <= after_seq:
                    continue
                if session is not None and item.get("session") != session:
                    continue
                events.append(item)
        events.sort(key=lambda event: event["seq"])
        return events


class Workflow:
    """Plan/grill/goal helpers backed by an injected chat engine."""

    def __init__(
        self,
        engine: Engine,
        log: EventLog,
        *,
        workdir: Path | None = None,
        memory_dir: Path | None = None,
        approval_path: Path | None = None,
    ) -> None:
        self.engine = engine
        self.log = log
        # None keeps the historical in-memory-only behaviour. The device
        # daemon passes an explicit path so another process can inspect and
        # decide its pending approvals.
        self.approval_path = Path(approval_path) if approval_path is not None else None
        self.workdir = workdir
        # Offline tests inject a tmp path; production uses the 0600 XDG dir.
        self.memory_dir = Path(memory_dir) if memory_dir is not None else DEFAULT_MEMORY_DIR
        # Pending approvals and background agents live only in memory. The lock
        # serialises approval state transitions across concurrent handlers.
        self._approval_lock = asyncio.Lock()
        self._approvals: dict[str, dict[str, str]] = {}
        self._approval_counter = 0
        self._agents: dict[str, dict[str, Any]] = {}
        self._agent_counter = 0

    async def _ask(self, system: str, user: str) -> str:
        """Send one chat request and collect its text chunks."""
        request = ChatRequest(
            messages=[
                {"role": "system", "content": system},
                {"role": "user", "content": user},
            ],
            stream=True,
            workspace=str(self.workdir) if self.workdir is not None else None,
        )
        deltas: list[str] = []
        finals: list[str] = []
        async for chunk in self.engine.chat(request):
            kind = getattr(chunk, "kind", None)
            text = getattr(chunk, "text", "")
            if not isinstance(text, str):
                continue
            if kind == "text_delta":
                deltas.append(text)
            elif kind == "final":
                finals.append(text)
        # NoiseEngine emits one `final`; streaming engines emit deltas. Prefer
        # deltas when both exist so a final summary is never double-counted.
        text = "".join(deltas) if deltas else "".join(finals)
        # error/tool_call/usage-only streams must not become a silent "".
        return text if text else NO_TEXT_REPLY

    async def plan(self, prompt: str) -> str:
        """Create an actionable plan; emit requested/completed or failed."""
        if not isinstance(prompt, str):
            raise ValueError("prompt must be a string")
        self.log.append("plan.requested", payload={"prompt_chars": len(prompt)})
        reply = await self._ask(_PLAN_SYSTEM, f"Create an actionable plan for:\n\n{prompt}")
        if reply == NO_TEXT_REPLY:
            self.log.append("plan.failed", payload={"prompt_chars": len(prompt)})
        else:
            self.log.append("plan.completed", payload={"reply_chars": len(reply)})
        return reply

    async def grill(self, plan_text: str) -> str:
        """Stress-test a plan; emit requested/completed or failed."""
        if not isinstance(plan_text, str):
            raise ValueError("plan_text must be a string")
        self.log.append("grill.requested", payload={"plan_chars": len(plan_text)})
        reply = await self._ask(_GRILL_SYSTEM, f"Stress-test this plan:\n\n{plan_text}")
        if reply == NO_TEXT_REPLY:
            self.log.append("grill.failed", payload={"plan_chars": len(plan_text)})
        else:
            self.log.append("grill.completed", payload={"reply_chars": len(reply)})
        return reply

    async def goal(self, title: str) -> dict:
        """Turn a title into a concrete goal; emit requested/completed/failed."""
        if not isinstance(title, str):
            raise ValueError("title must be a string")
        self.log.append("goal.requested", payload={"title_chars": len(title)})
        reply = await self._ask(_GOAL_SYSTEM, f"Turn this goal title into a goal:\n\n{title}")
        ok = reply != NO_TEXT_REPLY
        event = self.log.append(
            "goal.completed" if ok else "goal.failed",
            payload={"title_chars": len(title), "reply_chars": len(reply)},
        )
        return {
            "title": title,
            "reply": reply,
            "seq": event["seq"],
            "status": "ok" if ok else "error",
        }

    # -- durable inbox (shared with the device CLI) --------------------------

    @staticmethod
    def _load_approval_records(handle: Any) -> dict[str, dict[str, str]]:
        """Decode the inbox from an already-locked handle; malformed -> empty."""
        try:
            handle.seek(0)
            raw = handle.read()
            data = json.loads(raw) if raw else {}
        except (OSError, UnicodeError, ValueError):
            return {}
        if not isinstance(data, dict):
            return {}
        return {
            str(key): {str(k): str(v) for k, v in value.items()}
            for key, value in data.items()
            if isinstance(key, str) and isinstance(value, dict)
        }

    def _open_approval_file(self) -> Any:
        """Open the inbox under an exclusive lock; the caller owns the handle."""
        path = self.approval_path
        if path is None:
            raise ValueError("no approval path configured")
        path.parent.mkdir(parents=True, exist_ok=True, mode=0o700)
        fd = os.open(path, os.O_RDWR | os.O_CREAT, 0o600)
        try:
            os.fchmod(fd, 0o600)
            fcntl.flock(fd, fcntl.LOCK_EX)
            if os.fstat(fd).st_size > MAX_PAYLOAD_BYTES * 4:
                raise ValueError("approval inbox too large")
            return os.fdopen(fd, "r+b")
        except BaseException:
            os.close(fd)
            raise

    def _read_approval_file(self) -> dict[str, dict[str, str]]:
        """Read the 0600 approval inbox under a shared lock."""
        if self.approval_path is None:
            return {}
        try:
            fd = os.open(self.approval_path, os.O_RDONLY)
        except OSError:
            return {}
        try:
            fcntl.flock(fd, fcntl.LOCK_SH)
            if os.fstat(fd).st_size > MAX_PAYLOAD_BYTES * 4:
                return {}
            handle = os.fdopen(fd, "rb")
        except (OSError, UnicodeError, ValueError):
            with suppress(OSError):
                os.close(fd)
            return {}
        with handle:
            try:
                return self._load_approval_records(handle)
            except (OSError, UnicodeError, ValueError):
                return {}

    @staticmethod
    def _flush_approval_file(handle: Any, records: dict[str, dict[str, str]]) -> None:
        handle.seek(0)
        handle.truncate()
        handle.write(
            json.dumps(records, ensure_ascii=False, separators=(",", ":")).encode("utf-8")
        )
        handle.flush()
        os.fsync(handle.fileno())

    @staticmethod
    def _prune_approvals(
        records: dict[str, dict[str, str]], protect: frozenset[str] = frozenset()
    ) -> None:
        """Bound the inbox without evicting the record just written."""
        decided = [
            key for key, value in records.items()
            if key not in protect and value.get("status") != "pending"
        ]
        for key in decided[:-64]:
            records.pop(key, None)
        while len(records) > MAX_PENDING_APPROVALS:
            victims = [key for key in records if key not in protect]
            if not victims:
                break
            records.pop(victims[0], None)

    @staticmethod
    def _allocate_id(records: dict[str, dict[str, str]]) -> str:
        """Allocate an id from the locked inbox, never from a local counter alone.

        Two processes sharing the inbox both start their counters at zero; a
        locally generated id would collide and overwrite the other's request.
        The numeric shape is required by the TUI's ``apr-<digits>`` validator.
        """
        used = [
            int(key[4:]) for key in records if key.startswith("apr-") and key[4:].isdigit()
        ]
        next_id = max(used, default=0) + 1
        if next_id > 999_999_999_999:
            raise ValueError("approval id space exhausted")
        return f"apr-{next_id}"

    def _write_approval_file(
        self, updates: dict[str, dict[str, str]], *, protect: frozenset[str] | None = None
    ) -> None:
        """Merge approval records into the inbox under an exclusive lock."""
        if self.approval_path is None:
            return
        protected = protect or frozenset()
        with self._open_approval_file() as handle:
            current = self._load_approval_records(handle)
            current.update(updates)
            self._prune_approvals(current, protected)
            self._flush_approval_file(handle, current)

    @staticmethod
    def _expires_at(record: dict[str, str]) -> float:
        try:
            return float(record["expires_at"])
        except (KeyError, TypeError, ValueError):
            return 0.0

    @classmethod
    def _is_expired(cls, record: dict[str, str], now: float | None = None) -> bool:
        """Undated and malformed grants are stale: fail closed."""
        expiry = cls._expires_at(record)
        if expiry <= 0:
            return True
        return (time.time() if now is None else now) >= expiry

    @classmethod
    def _decide_record(
        cls, record: dict[str, str], final: str, now: float
    ) -> tuple[str, bool, bool]:
        """Apply one decision in place; return (status, expired event, decision event)."""
        if cls._is_expired(record, now):
            if record.get("status") != "expired":
                record["status"] = "expired"
                return "expired", True, False
            return "expired", False, False
        existing = str(record.get("status", "pending"))
        if existing != "pending":
            # Never flip a decision or audit it twice.
            return existing, False, False
        record["status"] = final
        return final, False, True

    # -- approvals -----------------------------------------------------------

    def request_approval(
        self, action: str, detail: str, *, fingerprint: str = ""
    ) -> str:
        """Queue a mutating ``action`` as pending and return its approval id.

        ``detail`` is the redacted, human-readable description of the exact
        action (command line or target path) and is deliberately NOT written to
        the event log. It is exposed only through :meth:`pending_approvals` and
        the private 0600 approval inbox, so a human can decide with full
        knowledge of what will run. ``fingerprint`` binds a grant to this exact
        request and is checked again before execution. A grant carries an
        expiry stamp and is never reusable after it lapses.
        """
        if not isinstance(action, str) or not isinstance(detail, str):
            raise ValueError("action and detail must be strings")
        # Leave room for the surrounding event envelope so a request is never
        # written to the inbox without its matching audit entry.
        if len(action.encode("utf-8")) > MAX_PAYLOAD_BYTES // 2:
            raise PayloadTooLarge("approval action too large")
        now = time.time()
        record: dict[str, str] = {
            "action": action,
            "detail": redact_text(detail),
            "fingerprint": fingerprint if isinstance(fingerprint, str) else "",
            "status": "pending",
            "created_at": str(now),
            "expires_at": str(now + APPROVAL_TTL_SECONDS),
        }
        if self.approval_path is None:
            self._approval_counter += 1
            approval_id = f"apr-{self._approval_counter}"
            record["id"] = approval_id
            self._approvals[approval_id] = record
        else:
            with self._open_approval_file() as handle:
                current = self._load_approval_records(handle)
                approval_id = self._allocate_id(current)
                record["id"] = approval_id
                current[approval_id] = record
                self._prune_approvals(current, frozenset({approval_id}))
                self._flush_approval_file(handle, current)
            self._approvals[approval_id] = dict(record)
        self.log.append(
            "approval.requested", payload={"approval_id": approval_id, "action": action}
        )
        return approval_id

    def pending_approvals(self) -> list[dict[str, str]]:
        """Return pending requests as ``approval_id`` / ``action`` / ``detail``.

        The detail is the full (redacted) description, never a bare action
        name. Records come from the shared 0600 inbox when configured, so the
        CLI can show requests created by a separate daemon process. Expired
        requests are not actionable and are omitted.
        """
        records = self._read_approval_file() if self.approval_path is not None else self._approvals
        pending: list[dict[str, str]] = []
        for approval_id, record in records.items():
            if record.get("status") != "pending" or self._is_expired(record):
                continue
            pending.append(
                {
                    "approval_id": approval_id,
                    "action": str(record.get("action", "")),
                    "detail": redact_text(str(record.get("detail", ""))),
                }
            )
        return pending

    def _approval_record(self, approval_id: str) -> dict[str, str] | None:
        if not isinstance(approval_id, str):
            return None
        durable = None
        if self.approval_path is not None:
            durable = self._read_approval_file().get(approval_id)
        if durable is not None:
            return durable
        return self._approvals.get(approval_id)

    def approval_status(self, approval_id: str, action: str | None = None) -> str:
        """Return an approval's state (optionally checking the bound action)."""
        record = self._approval_record(approval_id)
        if record is None:
            return "unknown"
        if action is not None and record.get("action") != action:
            return "mismatch"
        if self._is_expired(record):
            return "expired"
        return str(record.get("status", "pending"))

    def approval_fingerprint(self, approval_id: str) -> str:
        """Return the request digest bound to a live approval (empty if stale)."""
        record = self._approval_record(approval_id)
        if record is None or self._is_expired(record):
            return ""
        return str(record.get("fingerprint", ""))

    async def approve(self, approval_id: str, decision: str) -> dict:
        """Transition a pending approval once, under an inter-process lock."""
        if not isinstance(approval_id, str) or not isinstance(decision, str):
            raise ValueError("approval_id and decision must be strings")
        normalized = decision.strip().lower()
        if normalized in {"approve", "approved", "allow", "yes"}:
            final = "approved"
        elif normalized in {"deny", "denied", "reject", "rejected", "no"}:
            final = "denied"
        else:
            raise ValueError("invalid decision")

        action = ""
        status = "unknown"
        expired_event = False
        decided_event = False
        now = time.time()

        if self.approval_path is None:
            async with self._approval_lock:
                record = self._approvals.get(approval_id)
                if record is not None:
                    action = str(record.get("action", ""))
                    status, expired_event, decided_event = self._decide_record(
                        record, final, now
                    )
        else:
            # Read, check and write happen in ONE flock section. Two processes
            # deciding the same id cannot both win or double-audit the grant.
            with self._open_approval_file() as handle:
                current = self._load_approval_records(handle)
                record = current.get(approval_id)
                if record is not None:
                    action = str(record.get("action", ""))
                    status, expired_event, decided_event = self._decide_record(
                        record, final, now
                    )
                    if expired_event or decided_event:
                        self._prune_approvals(current, frozenset({approval_id}))
                        self._flush_approval_file(handle, current)
                    self._approvals[approval_id] = dict(record)

        if expired_event:
            self.log.append(
                "approval.expired", payload={"approval_id": approval_id, "action": action}
            )
        if decided_event:
            self.log.append(
                f"approval.{final}", payload={"approval_id": approval_id, "action": action}
            )
        return {"approval_id": approval_id, "action": action, "status": status}

    # -- background agents ---------------------------------------------------

    async def _run_agent(self, agent_id: str, session: str, prompt: str) -> None:
        """Run one agent to completion and record a secret-free status."""
        try:
            reply = await self._ask(_AGENT_SYSTEM, prompt)
            self._agents[agent_id]["status"] = "completed"
            self._agents[agent_id]["reply_chars"] = len(reply)
            self.log.append(
                "agent.completed",
                payload={"agent_id": agent_id, "session": session, "reply_chars": len(reply)},
            )
        except asyncio.CancelledError:
            self._agents[agent_id]["status"] = "cancelled"
            self.log.append("agent.cancelled", payload={"agent_id": agent_id})
            raise
        except Exception:
            # Never record the exception text: it may carry credentials.
            self._agents[agent_id]["status"] = "failed"
            self.log.append("agent.failed", payload={"agent_id": agent_id})

    async def background(self, session: str, prompt: str) -> str:
        """Start a background chat agent and return its id."""
        if not isinstance(session, str) or not isinstance(prompt, str):
            raise ValueError("session and prompt must be strings")
        self._agent_counter += 1
        agent_id = f"agent-{self._agent_counter}"
        self._agents[agent_id] = {"session": session, "status": "running", "task": None}
        task = asyncio.create_task(self._run_agent(agent_id, session, prompt))
        self._agents[agent_id]["task"] = task
        self.log.append(
            "agent.started", payload={"agent_id": agent_id, "session": session}
        )
        return agent_id

    def agent_status(self, agent_id: str) -> dict:
        """Secret-free status snapshot for a background agent."""
        record = self._agents.get(agent_id) if isinstance(agent_id, str) else None
        if record is None:
            return {"agent_id": agent_id, "status": "unknown"}
        return {
            "agent_id": agent_id,
            "session": record["session"],
            "status": record["status"],
        }

    async def cancel_agent(self, agent_id: str) -> bool:
        """Cancel a running agent; return False for unknown/finished agents."""
        record = self._agents.get(agent_id) if isinstance(agent_id, str) else None
        if record is None:
            return False
        task = record["task"]
        if task is None or task.done():
            return False
        task.cancel()
        with suppress(asyncio.CancelledError):
            await task
        return True

    # -- memory --------------------------------------------------------------

    def _memory_path(self, session: str) -> Path:
        """Hash the session so a hostile id can never escape the memory dir."""
        digest = hashlib.sha256(session.encode("utf-8")).hexdigest()
        return self.memory_dir / f"{digest}.jsonl"

    async def remember(self, session: str, text: str) -> None:
        """Append one private text to a session's 0600 memory file."""
        if not isinstance(session, str) or not isinstance(text, str):
            raise ValueError("session and text must be strings")
        self.memory_dir.mkdir(parents=True, exist_ok=True, mode=0o700)
        path = self._memory_path(session)
        fd = os.open(path, os.O_WRONLY | os.O_CREAT | os.O_APPEND, 0o600)
        with os.fdopen(fd, "a", encoding="utf-8") as handle:
            os.fchmod(handle.fileno(), 0o600)
            handle.write(json.dumps({"text": text}, ensure_ascii=False) + "\n")
        self.log.append("memory.remembered", payload={"chars": len(text)})

    async def recall(self, session: str) -> str:
        """Return a session's remembered texts joined by newlines."""
        if not isinstance(session, str):
            raise ValueError("session must be a string")
        try:
            lines = self._memory_path(session).read_text(encoding="utf-8").splitlines()
        except OSError:
            return ""
        texts: list[str] = []
        for line in lines:
            try:
                item = json.loads(line)
            except ValueError:
                continue
            if isinstance(item, dict) and isinstance(item.get("text"), str):
                texts.append(item["text"])
        return "\n".join(texts)

    # -- worktrees -----------------------------------------------------------

    def worktree(self, name: str) -> Path:
        """Create a git worktree inside ``workdir`` and return its path."""
        if not isinstance(name, str) or not _SAFE_WORKTREE_NAME.match(name):
            raise ValueError("invalid worktree name")
        if self.workdir is None:
            raise ValueError("no workdir configured")
        workdir = Path(self.workdir)
        target = workdir / ".worktrees" / name
        try:
            subprocess.run(
                [
                    "git", "-C", str(workdir), "worktree", "add",
                    str(target), "-b", f"muse-{name}",
                ],
                check=True,
                stdout=subprocess.DEVNULL,
                stderr=subprocess.DEVNULL,
            )
        except (OSError, subprocess.SubprocessError) as exc:
            raise ValueError("could not create worktree") from exc
        self.log.append("worktree.created", payload={"name": name})
        return target

    async def status(self) -> dict:
        """Secret-free summary derived from the event log."""
        events = self.log.replay()
        return {
            "events": len(events),
            "last_seq": events[-1]["seq"] if events else 0,
            "workdir": str(self.workdir) if self.workdir is not None else None,
        }


__all__ = [
    "APPROVAL_POLICY",
    "APPROVAL_TTL_SECONDS",
    "DEFAULT_EVENT_LOG_PATH",
    "DEFAULT_MEMORY_DIR",
    "MAX_PAYLOAD_BYTES",
    "NO_TEXT_REPLY",
    "EventLog",
    "PayloadTooLarge",
    "Workflow",
    "sanitize",
]
