"""Local tool handlers for Muse ``link.invoke`` calls.

Every argument crosses a trust boundary: paths are confined to one allowlisted
workspace (with symlink resolution), files and outputs are size-capped, shell
commands run only after an explicit approval, and every call is audited as a
secret-free event. No tool argument or result value is ever logged.
"""

from __future__ import annotations

import asyncio
import base64
import fnmatch
import hashlib
import json
import logging
import platform
import shutil
import socket
import os
import re
import shlex
import signal
import stat
import tempfile
import threading
import time
from collections.abc import Awaitable, Callable
from contextlib import suppress
from dataclasses import dataclass, field
from pathlib import Path
from typing import Any

try:  # optional only for older installs; the primary search path uses rg
    import regex
except ImportError:  # pragma: no cover - exercised by stale editable installs
    regex = None  # type: ignore[assignment]

from ..sanitize import redact_text
from .activity import ActivityStore

log = logging.getLogger(__name__)

# Bounded per-line matcher budget. ``regex`` supports a hard timeout, unlike
# ``re``; a catastrophic pattern such as ``(a+)+$`` can never stall a search.
SEARCH_LINE_TIMEOUT_S = 0.05
# Global git overrides applied to *every* fixed git argv. repo-local config such
# as ``core.fsmonitor`` is executable, so it must never be inherited by an
# auto-allowed read-only git form.
GIT_SAFE_CONFIG: tuple[str, ...] = (
    "-c", "core.fsmonitor=false", "-c", "core.pager=cat",
)

MAX_FILE_BYTES = 2 * 1024 * 1024
MAX_WRITE_BYTES = 2 * 1024 * 1024
MAX_OUTPUT_BYTES = 256 * 1024
# Gateway ceiling measured 2026-12-23: 250000-byte result delivered intact,
# 500000-byte result refused (result_too_large). Keep every payload under it.
MAX_CODE_READ_LINES = 10000
MAX_CODE_READ_BYTES = 240 * 1024
OUTPUT_HEAD_BYTES = 100 * 1024
OUTPUT_TAIL_BYTES = 100 * 1024
SPILL_DIR = Path(tempfile.gettempdir()) / "muse-bridge-output"
MAX_COMMAND_CHARS = 8192
MAX_PATH_CHARS = 4096
MAX_SHELLS = 16
SHELL_OUTPUT_CAP = 4 * 1024 * 1024
SHELL_TIMEOUT_S = 120.0
DEFAULT_SHELL_TIMEOUT_S = 120.0
# A longer invocation is possible only with an explicit human approval; the
# link watchdog still caps the invoke at 600 s as well.
MAX_COMMAND_TIMEOUT_S = 600.0
LIST_TIMEOUT_S = 10.0
GIT_TIMEOUT_S = 30.0
MAX_SCAN_FILES = 5000
MAX_SEARCH_RESULTS = 200
MAX_SEARCH_LINE_CHARS = 2000
MAX_WORKSPACE_CONFIG_BYTES = 64 * 1024
# A human needs time to notice a request and read its command. The link
# watchdog allows 120 s (DEFAULT_TIMEOUT_S) + 30 s, so this stays inside it.
APPROVAL_WAIT_S = 120.0
_SHELL_ID = re.compile(r"bg[1-9][0-9]{0,5}\Z")
# Characters a shell could reinterpret. The safe-command path never invokes a
# shell, but rejecting them keeps the advertised grammar unambiguous.
SHELL_METACHARS = frozenset(";|&$`><\n\r")
SAFE_LS_FLAGS = frozenset({"-la", "-l", "-a"})


def _workspaces_config_path() -> Path:
    """Resolve the config path at call time so tests can redirect HOME."""
    return Path(os.path.expanduser("~")) / ".config" / "muse-cli-bridge" / "workspaces.json"


def _read_workspace_config() -> list[Path]:
    """Read the optional 0600 roots file; a missing file means 'use cwd'."""
    path = _workspaces_config_path()
    try:
        info = path.lstat()
    except FileNotFoundError:
        return []
    except OSError:
        raise ToolError("invalid_workspace_config") from None
    if not stat.S_ISREG(info.st_mode) or info.st_mode & 0o077:
        raise ToolError("insecure_workspace_config")
    if info.st_size > MAX_WORKSPACE_CONFIG_BYTES:
        raise ToolError("invalid_workspace_config")
    try:
        raw = path.read_text(encoding="utf-8")
        data = json.loads(raw)
    except (OSError, UnicodeError, ValueError):
        raise ToolError("invalid_workspace_config") from None
    if isinstance(data, dict):
        values = data.get("workspaces", data.get("allowed_roots"))
    elif isinstance(data, list):
        values = data
    else:
        raise ToolError("invalid_workspace_config")
    if not isinstance(values, list) or not values:
        raise ToolError("invalid_workspace_config")
    roots: list[Path] = []
    for item in values:
        if (
            not isinstance(item, str)
            or not item.strip()
            or len(item) > MAX_PATH_CHARS
            or any(ord(char) < 32 or ord(char) == 127 for char in item)
        ):
            raise ToolError("invalid_workspace_config")
        roots.append(Path(os.path.expanduser(item)))
    return roots


def _validate_roots(candidates: list[Path]) -> tuple[Path, ...]:
    """Resolve, verify and deduplicate every configured root."""
    roots: list[Path] = []
    for candidate in candidates:
        try:
            resolved = candidate.resolve(strict=True)
        except (OSError, RuntimeError):
            raise ToolError("invalid_workspace") from None
        if not resolved.is_dir():
            raise ToolError("invalid_workspace")
        # A config reader must never grant the whole filesystem. Only the
        # explicit TUI force flag (add_workspace_root(force=True)) may bypass.
        if resolved.parent == resolved:
            raise ToolError("workspace_root_forbidden")
        if resolved not in roots:
            roots.append(resolved)
    return tuple(roots)


def load_workspace_roots(explicit: Path | str | None = None) -> tuple[Path, ...]:
    """Validate and return the allowlisted roots (explicit arg wins over config)."""
    if explicit is not None:
        candidates = [Path(explicit)]
    else:
        candidates = _read_workspace_config() or [Path.cwd()]
    return _validate_roots(candidates)


# --- workspace config mutation (local bridge methods only) --------------------
#
# These helpers are the single source for both the daemon's allowlist and the
# TUI's Configurações panel. Every write is a private 0600 file; values are
# never logged or returned as anything but path strings. ``ToolError.code`` is
# fixed, so callers can map it to a content-free bridge error.


def _stored_roots() -> list[str]:
    """Return the configured roots, or an empty list when no file exists."""
    if not _workspaces_config_path().exists():
        return []
    return [str(root) for root in _read_workspace_config()]


def configured_workspace_roots() -> list[str]:
    """Effective roots shown in the TUI (cwd is the implicit default)."""
    return _stored_roots() or [str(Path.cwd())]


def _normalized_root(value: Any, *, must_exist: bool) -> Path:
    """Validate and resolve one path token; reject control characters."""
    if not isinstance(value, str):
        raise ToolError("invalid_workspace_path")
    text = value.strip()
    if (
        not text
        or len(text) > MAX_PATH_CHARS
        or any(ord(char) < 32 or ord(char) == 127 for char in text)
    ):
        raise ToolError("invalid_workspace_path")
    try:
        resolved = Path(os.path.expanduser(text)).resolve(strict=must_exist)
    except (OSError, RuntimeError, ValueError):
        raise ToolError("invalid_workspace_path") from None
    if must_exist and not resolved.is_dir():
        raise ToolError("invalid_workspace_path")
    return resolved


def _write_private_json(path: Path, payload: Any) -> None:
    """Atomically replace *path* with private 0600 JSON; never log its content."""
    path.parent.mkdir(parents=True, exist_ok=True, mode=0o700)
    text = json.dumps(payload, ensure_ascii=False, indent=2) + "\n"
    fd: int | None = None
    try:
        fd = os.open(path, os.O_WRONLY | os.O_CREAT | os.O_TRUNC, 0o600)
        os.fchmod(fd, 0o600)
        with os.fdopen(fd, "w", encoding="utf-8") as handle:
            fd = None
            handle.write(text)
            handle.flush()
            os.fsync(handle.fileno())
    finally:
        if fd is not None:
            os.close(fd)


def _write_workspace_config(values: list[str]) -> None:
    """Atomically replace the 0600 roots file with *values*."""
    _write_private_json(_workspaces_config_path(), {"workspaces": values})


# --- approval mode (local bridge config only) ---------------------------------
#
# ``on-request`` is the default and the fail-closed value: an absent, insecure
# or malformed file can never silently enable auto-approval. ``trusted`` is an
# explicit, persisted user opt-in for in-workspace file calls only; shell tools
# still need a human. ``auto`` is a second explicit opt-in that executes every
# device command (including shell) with no approval request at all. No secret
# is stored here.

APPROVAL_MODES: frozenset[str] = frozenset({"on-request", "trusted", "auto"})
DEFAULT_APPROVAL_MODE = "on-request"
MAX_APPROVAL_CONFIG_BYTES = 4 * 1024


def _approval_config_path() -> Path:
    """Resolve the config path at call time so tests can redirect HOME."""
    return Path(os.path.expanduser("~")) / ".config" / "muse-cli-bridge" / "approval.json"


def load_approval_mode() -> str:
    """Return the persisted mode; any anomaly fails closed to ``on-request``."""
    path = _approval_config_path()
    try:
        info = path.lstat()
    except OSError:  # missing, unreadable or broken symlink
        return DEFAULT_APPROVAL_MODE
    if (
        not stat.S_ISREG(info.st_mode)
        or info.st_mode & 0o077
        or info.st_size > MAX_APPROVAL_CONFIG_BYTES
    ):
        return DEFAULT_APPROVAL_MODE
    try:
        data = json.loads(path.read_text(encoding="utf-8"))
    except (OSError, UnicodeError, ValueError):
        return DEFAULT_APPROVAL_MODE
    mode = data.get("mode") if isinstance(data, dict) else None
    return mode if isinstance(mode, str) and mode in APPROVAL_MODES else DEFAULT_APPROVAL_MODE


def save_approval_mode(mode: Any) -> str:
    """Validate and persist one mode; return the canonical value."""
    if not isinstance(mode, str) or mode not in APPROVAL_MODES:
        raise ToolError("invalid_approval_mode")
    try:
        _write_private_json(_approval_config_path(), {"mode": mode})
    except OSError:
        # A full disk or a read-only home must surface as a fixed code, never
        # as a traceback carrying a path or a credential-bearing exception.
        raise ToolError("state_write_failed") from None
    return mode


def _protected_config_paths() -> tuple[Path, ...]:
    """Resolved local-only config files that no tool invoke may write.

    Both factories are called at request time so a redirected HOME is honoured.
    One unresolvable path must never disable the guard for the other.
    """
    protected: list[Path] = []
    for factory in (_approval_config_path, _workspaces_config_path,
                    lambda: ActivityStore().autonomy_path,
                    lambda: ActivityStore().timeline_path):
        try:
            protected.append(factory().resolve(strict=False))
        except (OSError, RuntimeError, ValueError):
            continue
    return tuple(protected)


def add_workspace_root(raw: Any, *, force: bool = False) -> list[str]:
    """Validate, resolve and append one root; return the new effective list."""
    resolved = _normalized_root(raw, must_exist=True)
    if resolved.parent == resolved and not force:
        raise ToolError("workspace_root_forbidden")
    values = _stored_roots()
    try:
        known = {_normalized_root(item, must_exist=False) for item in values}
    except ToolError:
        known = set()
    if resolved not in known:
        values.append(str(resolved))
    _write_workspace_config(values)
    return values


def remove_workspace_root(raw: Any) -> list[str]:
    """Remove one root by resolved path; return the new effective list."""
    target = _normalized_root(raw, must_exist=False)
    values = _stored_roots()
    if not values:
        return [str(Path.cwd())]
    kept: list[str] = []
    for item in values:
        try:
            resolved = _normalized_root(item, must_exist=False)
        except ToolError:
            kept.append(item)  # preserve an unknown entry verbatim
            continue
        if resolved != target:
            kept.append(item)
    if not kept:
        # An empty config is invalid for the daemon; fall back to cwd instead.
        try:
            _workspaces_config_path().unlink()
        except FileNotFoundError:
            pass
        except OSError:
            raise ToolError("invalid_workspace_config") from None
        return [str(Path.cwd())]
    _write_workspace_config(kept)
    return kept


# commands_v2 advertised in link.register. The shape matches muser's tool defs.
DEFAULT_COMMANDS: dict[str, dict[str, Any]] = {
    "code.read": {
        "description": "Read a UTF-8 text file in the workspace with line numbers.",
        "required": {"path": {"type": "string"}},
        "optional": {
            "offset": {"type": "integer", "description": "1-based first line."},
            "limit": {"type": "integer", "description": "Lines to read (max 10000, byte-capped 240KB, next_offset)."},
        },
    },
    "code.write": {
        "description": "Create or overwrite a text file in the workspace (requires approval).",
        "required": {
            "path": {"type": "string"},
            "content": {"type": "string"},
        },
        "optional": {},
    },
    "code.edit": {
        "description": "Replace an exact, unique string in a workspace file (requires approval).",
        "required": {
            "path": {"type": "string"},
            "old_string": {"type": "string"},
            "new_string": {"type": "string"},
        },
        "optional": {"replace_all": {"type": "boolean"}},
    },
    "code.list": {
        "description": "List or grep files under a workspace folder without a shell.",
        "required": {},
        "optional": {
            "path": {"type": "string"},
            "pattern": {"type": "string", "description": "Glob, e.g. src/**/*.py."},
            "grep": {"type": "string", "description": "Optional regular expression."},
            "ignore_case": {"type": "boolean"},
            "limit": {"type": "integer"},
        },
    },
    "code.delete": {
        "description": "Delete one regular file in the workspace (requires approval).",
        "required": {"path": {"type": "string"}},
        "optional": {},
    },
    "code.rename": {
        "description": "Rename or move a file between two workspace paths (requires approval).",
        "required": {"src": {"type": "string"}, "dst": {"type": "string"}},
        "optional": {},
    },
    "code.mkdir": {
        "description": "Create a directory, including parents, in the workspace (requires approval).",
        "required": {"path": {"type": "string"}},
        "optional": {},
    },
    "code.copy": {
        "description": "Copy a file inside the workspace (requires approval).",
        "required": {"src": {"type": "string"}, "dst": {"type": "string"}},
        "optional": {},
    },
    "code.search": {
        "description": "Recursive, regex-based text search in the workspace (read-only).",
        "required": {"query": {"type": "string"}},
        "optional": {
            "path": {"type": "string"},
            "ignore_case": {"type": "boolean"},
            "limit": {"type": "integer", "description": "Max 200 matches."},
        },
    },
    "file.info": {
        "description": "Return mode, size and directory/file flags for a workspace path (read-only).",
        "required": {"path": {"type": "string"}},
        "optional": {},
    },
    "file.read_base64": {
        "description": "Read a chunk of a workspace file as base64 (read-only). Use offset/length to page large files; returns sha256 of the chunk.",
        "required": {"path": {"type": "string"}},
        "optional": {
            "offset": {"type": "integer", "description": "Byte offset, default 0."},
            "length": {"type": "integer", "description": "Bytes to read, max 262144."},
        },
    },
    "file.write_base64": {
        "description": "Write a base64 chunk to a workspace file (requires approval). offset=0 truncates/creates; offset>0 must equal current size (append). Returns size and sha256 of chunk.",
        "required": {"path": {"type": "string"}, "base64": {"type": "string"}},
        "optional": {"offset": {"type": "integer", "description": "Byte offset, default 0."}},
    },
    "file.sha256": {
        "description": "SHA-256 and size of a workspace file (read-only).",
        "required": {"path": {"type": "string"}},
        "optional": {},
    },
    "git.status": {
        "description": "Run git status --short via list-form argv in the workspace (read-only).",
        "required": {},
        "optional": {"path": {"type": "string"}},
    },
    "git.diff": {
        "description": "Run git diff --stat via list-form argv in the workspace (read-only).",
        "required": {},
        "optional": {"path": {"type": "string"}},
    },
    "system.run": {
        "description": (
            "Run an approved command in a shell inside the workspace. Strict read-only forms "
            "(pwd, ls, cat, git status, git diff --stat, rg) run without approval. "
            "Set background=true for a long-running process or pty=true for a terminal. "
            "Approval grants full shell privileges inside the chosen cwd "
            "(an allowlisted directory, not a chroot)."
        ),
        "required": {"command": {"type": "string"}},
        "optional": {
            "cwd": {"type": "string"},
            "timeout_ms": {"type": "integer", "description": "Max 120000 without approval."},
            "timeout_s": {"type": "number", "description": "Max 120 without approval, 600 with."},
            "background": {"type": "boolean"},
            "pty": {"type": "boolean"},
        },
    },
    "shell.output": {
        "description": "Read new output from a background shell.",
        "required": {"shell_id": {"type": "string", "description": "e.g. bg1"}},
        "optional": {
            "since": {"type": "integer"},
            "wait_s": {"type": "integer", "description": "Max 30."},
        },
    },
    "shell.kill": {
        "description": "Stop a background shell.",
        "required": {"shell_id": {"type": "string"}},
        "optional": {},
    },
    "shell.list": {
        "description": "List background shells and their status.",
        "required": {},
        "optional": {},
    },
    "shell.pause": {
        "description": "Pause a background shell (SIGSTOP; requires approval).",
        "required": {"shell_id": {"type": "string"}},
        "optional": {},
    },
    "shell.resume": {
        "description": "Resume a paused background shell (SIGCONT; requires approval).",
        "required": {"shell_id": {"type": "string"}},
        "optional": {},
    },
    "bridge.health": {
        "description": "Bridge health snapshot (read-only): version, approval mode, roots count, shells, uptime, limits. No secrets.",
        "required": {},
        "optional": {},
    },
    "system.info": {
        "description": "Host snapshot (read-only): OS, kernel, arch, CPU count, load, memory, disk of workspace, uptime. No env/secrets.",
        "required": {},
        "optional": {},
    },
    "git.log": {
        "description": "git log --oneline -n via list-form argv (read-only).",
        "required": {},
        "optional": {"path": {"type": "string"}, "limit": {"type": "integer", "description": "Max 100."}},
    },
    "git.branch": {
        "description": "Current git branch + short HEAD (read-only).",
        "required": {},
        "optional": {"path": {"type": "string"}},
    },
    "shell.write": {
        "description": "Write text to a background shell stdin (requires approval). Enables interactive prompts in bg shells.",
        "required": {"shell_id": {"type": "string"}, "text": {"type": "string"}},
        "optional": {"eof": {"type": "boolean"}},
    },
    "device.batch": {
        "description": "Run up to 20 read-only commands in one invoke (code.read/list/search, file.info/sha256, git.*, bridge.health, system.info, shell.list/output, activity.list). Mutating commands are refused per-item.",
        "required": {"calls": {"type": "array"}},
        "optional": {},
    },
    "process.list": {"description": "List processes (read-only): pid, ppid, cpu, mem, comm; optional filter/limit.", "required": {}, "optional": {"filter": {"type": "string"}, "limit": {"type": "integer", "description": "Max 200."}}},
    "process.kill": {"description": "Kill one process by pid, TERM default or KILL (requires approval; refuses pid<=1 and bridge itself).", "required": {"pid": {"type": "integer"}}, "optional": {"signal": {"type": "string", "description": "TERM/KILL/INT/HUP."}}},
    "file.search": {"description": "Structured ripgrep search in workspace (read-only): path, line, text.", "required": {"query": {"type": "string"}}, "optional": {"path": {"type": "string"}, "ignore_case": {"type": "boolean"}, "limit": {"type": "integer", "description": "Max 500."}}},
    "net.check": {"description": "TCP connect check host:port, short timeout (read-only).", "required": {"host": {"type": "string"}, "port": {"type": "integer"}}, "optional": {"timeout_s": {"type": "number", "description": "Max 5."}}},
    "pkg.info": {"description": "Installed package info via dpkg-query/pacman/rpm (read-only) + binary path.", "required": {"name": {"type": "string"}}, "optional": {}},
    "device.batch_write": {"description": "Up to 20 explicitly listed file mutations in one invoke under one approval (code.write/edit/delete/rename/mkdir/copy, file.write_base64).", "required": {"calls": {"type": "array"}}, "optional": {}},
    "screen.capture": {"description": "Silent screenshot via spectacle/grim to a workspace PNG (requires approval). Returns path+bytes.", "required": {}, "optional": {"path": {"type": "string"}}},
    "activity.list": {
        "description": "Activity timeline per task id plus autonomy config (read-only).",
        "required": {},
        "optional": {"task_id": {"type": "string"}, "limit": {"type": "integer"}},
    },
    "activity.pause": {
        "description": "Pause local/scheduled work: mutating invokes are refused until resume.",
        "required": {},
        "optional": {},
    },
    "activity.resume": {
        "description": "Resume paused local work (requires approval).",
        "required": {},
        "optional": {},
    },
    "activity.config": {
        "description": "Get or set autonomy config: proactive_read_only, local_opt_in, approval_instructions (set requires approval).",
        "required": {},
        "optional": {
            "proactive_read_only": {"type": "boolean"},
            "local_opt_in": {"type": "boolean"},
            "approval_instructions": {"type": "string"},
        },
    },
    "activity.correct": {
        "description": "Attach a correction to a task id on its timeline (requires approval).",
        "required": {"task_id": {"type": "string"}, "text": {"type": "string"}},
        "optional": {},
    },
}

MUTATING_COMMANDS = frozenset({
    "code.write",
    "code.edit",
    "code.delete",
    "code.rename",
    "code.mkdir",
    "code.copy",
    "file.write_base64",
    "system.run",
    "shell.write",
    "shell.pause",
    "shell.resume",
    "activity.resume",
    "activity.config",
    "activity.correct",
    "process.kill",
    "device.batch_write",
    "screen.capture",
})
_MUTATING = MUTATING_COMMANDS  # backwards-compatible internal alias
# Trusted mode may auto-approve ONLY these file tools: each has explicit path
# arguments that _resolve_file() proves contained. Shell-like tools (system.run,
# shell.*) can express arbitrary escapes (.., ~, $HOME, cd, redirects) that no
# text inspection can prove safe, so they are never in this set.
TRUSTED_AUTO_FILE_TOOLS: frozenset[str] = frozenset({
    "code.write",
    "code.edit",
    "code.delete",
    "code.rename",
    "code.mkdir",
    "code.copy",
    "file.write_base64",
})
# A remote invoke must never be able to name an approval id or fingerprint.
_REMOTE_APPROVAL_KEYS = frozenset({
    "approval_id", "approval_fingerprint", "_approval", "_approval_id",
})
Handler = Callable[["DeviceTools", dict[str, Any]], Awaitable[dict[str, Any]]]
Approver = Callable[[str, str], Awaitable[Any] | Any]


class ToolError(RuntimeError):
    """A tool failure whose ``code`` is a fixed, content-free token."""

    def __init__(self, code: str) -> None:
        super().__init__(code)
        self.code = code


@dataclass(frozen=True)
class _SafeCommand:
    """An exact, read-only ``system.run`` form bound to list-form argv."""

    form: str
    argv: tuple[str, ...]


@dataclass
class _Shell:
    ident: str
    command: str
    cwd: Path
    process: asyncio.subprocess.Process
    output: bytearray = field(default_factory=bytearray)
    running: bool = True
    paused: bool = False
    exit_code: int | None = None
    changed: asyncio.Event = field(default_factory=asyncio.Event)
    tasks: list[asyncio.Task[None]] = field(default_factory=list)
    deadline_task: asyncio.Task[None] | None = None

    def snapshot(self, *, include_command: bool = True) -> dict[str, Any]:
        result: dict[str, Any] = {
            "id": self.ident,
            "pid": self.process.pid,
            "running": self.running,
            "paused": self.paused,
            "exit_code": self.exit_code,
        }
        if include_command:
            result["command"] = self.command
        return result


class BackgroundShells:
    """Bounded registry of background shells started through ``system.run``."""

    def __init__(self) -> None:
        self._shells: dict[str, _Shell] = {}
        self._counter = 0

    @staticmethod
    def _flags() -> dict[str, Any]:
        # A new session lets kill() terminate the whole process tree on POSIX.
        return {"start_new_session": True} if os.name == "posix" else {}

    async def _pump(self, stream: asyncio.StreamReader, shell: _Shell) -> None:
        while True:
            chunk = await stream.read(4096)
            if not chunk:
                break
            room = SHELL_OUTPUT_CAP - len(shell.output)
            if room > 0:
                shell.output.extend(chunk[:room])
            shell.changed.set()
        shell.changed.set()

    async def start(
        self, command: str, cwd: Path, *, shell: str = "sh", timeout_s: float | None = None
    ) -> dict[str, Any]:
        if len(self._shells) >= MAX_SHELLS:
            raise ToolError("too_many_shells")
        process = await asyncio.create_subprocess_exec(
            shell,
            "-c",
            command,
            cwd=str(cwd),
            stdin=asyncio.subprocess.PIPE,
            stdout=asyncio.subprocess.PIPE,
            stderr=asyncio.subprocess.PIPE,
            **self._flags(),
        )
        self._counter += 1
        ident = f"bg{self._counter}"
        record = _Shell(ident=ident, command=command, cwd=cwd, process=process)
        self._shells[ident] = record
        for stream in (process.stdout, process.stderr):
            if stream is not None:
                record.tasks.append(asyncio.create_task(self._pump(stream, record)))
        record.tasks.append(asyncio.create_task(self._watch(record)))
        if timeout_s is not None and timeout_s > 0:
            record.deadline_task = asyncio.create_task(self._deadline(record, timeout_s))
        # Let startup errors and the first lines surface before returning.
        with suppress(TimeoutError):
            await self.output(ident, wait_s=1)
        return record.snapshot()

    async def _deadline(self, shell: _Shell, timeout_s: float) -> None:
        """Kill a background shell when its approved timeout elapses."""
        try:
            await asyncio.sleep(timeout_s)
            if shell.running:
                log.info("background shell reached its approved timeout")
                await self.kill(shell.ident)
        except asyncio.CancelledError:
            raise

    async def _watch(self, shell: _Shell) -> None:
        try:
            code = await shell.process.wait()
            shell.exit_code = code
        finally:
            shell.running = False
            shell.changed.set()

    async def output(
        self, shell_id: str, *, since: int = 0, wait_s: int = 0
    ) -> dict[str, Any]:
        shell = self._get(shell_id)
        if wait_s > 0 and shell.running:
            loop = asyncio.get_running_loop()
            deadline = loop.time() + min(30, wait_s)
            # Wait for the process to settle (or for the deadline), not merely
            # for the first new byte, so a second line is included in the read.
            while shell.running and loop.time() < deadline:
                shell.changed.clear()
                with suppress(TimeoutError):
                    async with asyncio.timeout(0.1):
                        await shell.changed.wait()
        chunk = bytes(shell.output[since:])
        return {
            "id": shell.ident,
            "output": DeviceTools._compress_output(chunk, "shell")[0],
            "next_offset": len(shell.output),
            "running": shell.running,
            "exit_code": shell.exit_code,
            "truncated": len(shell.output) >= SHELL_OUTPUT_CAP,
        }

    def _get(self, shell_id: str) -> _Shell:
        if not isinstance(shell_id, str) or not _SHELL_ID.match(shell_id):
            raise ToolError("invalid_shell_id")
        shell = self._shells.get(shell_id)
        if shell is None:
            raise ToolError("shell_not_found")
        return shell

    async def pause(self, shell_id: str) -> dict[str, Any]:
        shell = self._get(shell_id)
        if shell.running and not shell.paused:
            self._terminate(shell.process, getattr(signal, "SIGSTOP", signal.SIGTERM))
            shell.paused = True
            shell.changed.set()
        return {"id": shell.ident, "paused": shell.paused, "running": shell.running}

    async def resume(self, shell_id: str) -> dict[str, Any]:
        shell = self._get(shell_id)
        if shell.running and shell.paused:
            self._terminate(shell.process, getattr(signal, "SIGCONT", signal.SIGTERM))
            shell.paused = False
            shell.changed.set()
        return {"id": shell.ident, "paused": shell.paused, "running": shell.running}

    async def kill(self, shell_id: str) -> dict[str, Any]:
        shell = self._get(shell_id)
        deadline = shell.deadline_task
        if deadline is not None and not deadline.done() and deadline is not asyncio.current_task():
            deadline.cancel()
        if shell.running:
            if shell.paused:  # a stopped process cannot act on SIGTERM
                self._terminate(shell.process, getattr(signal, "SIGCONT", signal.SIGTERM))
                shell.paused = False
            self._terminate(shell.process, signal.SIGTERM)
            try:
                async with asyncio.timeout(5):
                    await shell.process.wait()
            except TimeoutError:
                self._terminate(shell.process, getattr(signal, "SIGKILL", signal.SIGTERM))
                with suppress(Exception):  # noqa: BLE001 - best effort on shutdown
                    await shell.process.wait()
        shell.running = False
        shell.exit_code = shell.process.returncode
        shell.changed.set()
        return {"id": shell.ident, "killed": True, "running": False}

    @staticmethod
    def _terminate(process: asyncio.subprocess.Process, sig: int) -> None:
        with suppress(ProcessLookupError, PermissionError, OSError):
            if os.name == "posix":
                os.killpg(process.pid, sig)
            else:
                process.send_signal(sig)

    async def write(self, shell_id: str, text: str, *, eof: bool = False) -> dict[str, Any]:
        shell = self._get(shell_id)
        if not shell.running or shell.process.stdin is None:
            raise ToolError("shell_not_running")
        if len(text) > 65536:
            raise ToolError("input_too_large")
        try:
            shell.process.stdin.write(text.encode("utf-8", "replace"))
            await shell.process.stdin.drain()
            if eof:
                shell.process.stdin.close()
        except (BrokenPipeError, ConnectionResetError, OSError):
            raise ToolError("shell_not_running") from None
        return {"id": shell.ident, "written": len(text), "eof": eof, "running": shell.running}

    def all(self) -> list[dict[str, Any]]:
        return [shell.snapshot() for shell in self._shells.values()]

    async def close_all(self) -> None:
        for ident in list(self._shells):
            with suppress(ToolError):
                await self.kill(ident)


class DeviceTools:
    """Allowlisted local tools backed by one or more workspace roots.

    ``allowed_roots`` wins over ``workspace``; with neither supplied the roots
    come from ``~/.config/muse-cli-bridge/workspaces.json`` (0600) and default
    to the current directory when that file is absent. ``workspace`` remains
    the primary root and is kept for callers that expect a single value.
    """

    def __init__(
        self,
        workspace: Path | str | None = None,
        *,
        allowed_roots: list[Path] | tuple[Path, ...] | None = None,
        workflow: Any = None,
        event_log: Any = None,
        approval_wait_s: float = APPROVAL_WAIT_S,
        on_approval: Approver | None = None,
        shells: BackgroundShells | None = None,
        config_backed: bool | None = None,
        approval_mode: str | None = None,
        activity: ActivityStore | None = None,
    ) -> None:
        self._started_at = time.monotonic()
        self._read_cache: dict[str, tuple[int, int, bytes]] = {}
        self._cache_hits = 0
        self._cache_misses = 0
        self.activity = activity if activity is not None else ActivityStore()
        if allowed_roots is not None:
            if isinstance(allowed_roots, (str, bytes)) or not hasattr(allowed_roots, "__iter__"):
                raise ToolError("invalid_workspace")
            roots = _validate_roots([Path(item) for item in allowed_roots])
        else:
            roots = load_workspace_roots(workspace)
        if not roots:
            raise ToolError("invalid_workspace")
        # A daemon started with explicit --workspace flags must keep those roots
        # even if a workspaces.json happens to exist. Only instances whose roots
        # came from the config (the embedded TUI daemon) track config mutations.
        if config_backed is None:
            config_backed = allowed_roots is None and workspace is None
        self._config_backed = config_backed
        self._roots_lock = threading.RLock()
        self.allowed_roots: tuple[Path, ...] = roots
        self.workspace = roots[0]
        self._workflow = workflow
        self._log = event_log
        self._approval_wait_s = max(0.0, float(approval_wait_s))
        self._on_approval = on_approval
        self._shells = shells if shells is not None else BackgroundShells()
        self._mode_explicit = approval_mode is not None
        if approval_mode is None:
            self._approval_mode = load_approval_mode()
        elif isinstance(approval_mode, str) and approval_mode in APPROVAL_MODES:
            self._approval_mode = approval_mode
        else:
            raise ToolError("invalid_approval_mode")

    # -- approval mode --------------------------------------------------------

    def approval_mode(self) -> str:
        """Return the active (``on-request``, ``trusted`` or ``auto``) mode."""
        return self._approval_mode

    def set_approval_mode(self, mode: Any) -> str:
        """Persist and activate a mode; only this explicit call enables auto."""
        self._approval_mode = save_approval_mode(mode)
        return self._approval_mode

    def workspace_snapshot(self) -> tuple[Path, tuple[Path, ...]]:
        """Return ``(primary, roots)`` read together under one lock.

        ``reload_roots()`` swaps both attributes; a caller that reads them in
        two separate unlocked steps could advertise a primary that is no longer
        in the allowlist. This is the single consistent view for registration.
        """
        with self._roots_lock:
            return self.workspace, self.allowed_roots

    def reload_roots(self) -> None:
        """Re-read config-backed workspaces and approval mode before a call.

        The embedded TUI daemon keeps one DeviceTools instance for its whole
        lifetime, so a CLI mode switch or workspace mutation would otherwise
        stay invisible until a restart. A transient/invalid config never
        replaces an existing value.
        """
        if self._config_backed:
            if not self._mode_explicit:
                try:
                    self._approval_mode = load_approval_mode()
                except Exception:  # noqa: BLE001 - keep the last known mode
                    pass
            try:
                roots = load_workspace_roots()
            except ToolError:
                log.warning("workspace config reload failed; keeping current roots")
                return
            with self._roots_lock:
                self.allowed_roots = roots
                self.workspace = roots[0]

    # -- helpers -------------------------------------------------------------

    def _audit(self, kind: str, payload: dict[str, Any]) -> None:
        if self._log is None:
            return
        try:
            self._log.append(kind, payload=payload)
        except Exception as exc:  # noqa: BLE001 - audit must never break a tool call
            log.warning("device audit write failed: %s", type(exc).__name__)

    @staticmethod
    def _audit_id(invoke_id: str | None) -> str:
        if not invoke_id:
            return ""
        return hashlib.sha256(invoke_id.encode("utf-8", "replace")).hexdigest()[:12]

    def _contained(self, path: Path) -> bool:
        """True only when the resolved path is inside one of the allowed roots."""
        return any(self._is_relative_to(path, root) for root in self.allowed_roots)

    @staticmethod
    def _is_relative_to(path: Path, root: Path) -> bool:
        try:
            path.relative_to(root)
            return True
        except ValueError:
            return False

    def _candidates(self, raw: str, base: Path | None) -> list[Path]:
        candidate = Path(raw)
        if candidate.is_absolute():
            return [candidate]
        if base is not None:
            return [base / candidate]
        return [root / candidate for root in self.allowed_roots]

    def _resolve(self, raw: Any, *, base: Path | None = None) -> Path:
        """Resolve a caller path and prove it stays inside an allowed root."""
        if not isinstance(raw, str) or not raw.strip():
            raise ToolError("invalid_path")
        if len(raw) > MAX_PATH_CHARS or any(ord(char) < 32 or ord(char) == 127 for char in raw):
            raise ToolError("invalid_path")
        fallback: Path | None = None
        for candidate in self._candidates(raw, base):
            try:
                resolved = candidate.resolve(strict=False)
            except (OSError, RuntimeError):
                continue
            if not self._contained(resolved):
                continue
            # With several roots a relative name can exist in more than one.
            # Prefer an existing target; otherwise keep the first root so that
            # create/write tools still get a deterministic destination.
            if resolved.exists() or resolved.is_symlink():
                return resolved
            if fallback is None:
                fallback = resolved
        if fallback is not None:
            return fallback
        raise ToolError("path_outside_workspace")

    def _resolve_file(self, raw: Any, *, base: Path | None = None) -> Path:
        """Contained path with no symlink traversal, for read/write/edit.

        ``_resolve`` follows symlinks to prove containment. A same-workspace
        symlink would then look like its target and lose the link identity, so
        file-mutating tools also compare the lexically normalised path with the
        fully resolved one and refuse when they differ.
        """
        resolved = self._resolve(raw, base=base)
        for candidate in self._candidates(raw, base):
            lexical = Path(os.path.normpath(str(candidate)))
            if lexical == resolved:
                return resolved
        raise ToolError("unsafe_file")

    def _run_cwd(self, params: dict[str, Any]) -> Path:
        """Resolve ``system.run``'s cwd against the PRIMARY workspace root.

        A missing cwd means the primary root itself, never the process cwd (the
        daemon may be started from anywhere). A supplied path is resolved with
        the primary root as its base so a relative name cannot silently bind to
        a secondary root; absolute paths still go through the containment
        check. The returned path is always resolved and inside an allowed root.
        """
        raw = params.get("cwd")
        if raw is None or (isinstance(raw, str) and not raw.strip()):
            cwd = self.workspace
        else:
            cwd = self._resolve(raw, base=self.workspace)
        if not cwd.is_dir():
            raise ToolError("invalid_directory")
        return cwd

    def _trusted_allows(self, command: str, params: dict[str, Any]) -> bool:
        """Conservative gate for trusted-mode auto-approval.

        Only the explicit file-tool allowlist is eligible. ``system.run`` and
        every other shell-like tool ALWAYS require a human: a shell command is
        an arbitrary program, and redirects, ``..``, ``~``, ``$HOME``, ``cd`` or
        environment changes cannot be proven contained by inspecting its text.
        For eligible file tools, every path argument must still resolve inside
        an allowed root under the same rules the handler uses, so a symlink or
        an outside path also falls back to human approval.
        """
        if command not in TRUSTED_AUTO_FILE_TOOLS:
            return False
        path_keys = {
            "code.write": ("path",),
            "code.edit": ("path",),
            "code.delete": ("path",),
            "code.mkdir": ("path",),
            "code.rename": ("src", "dst"),
            "code.copy": ("src", "dst"),
            "file.write_base64": ("path",),
        }
        for key in path_keys[command]:
            raw = params.get(key)
            if raw is None or (isinstance(raw, str) and not raw.strip()):
                return False
            try:
                self._resolve_file(raw)
            except ToolError:
                return False
        return True

    def _assert_config_not_targeted(self, params: dict[str, Any]) -> None:
        """Reject tool params that target a local-only bridge config file.

        ``set_approval_mode`` and the workspace helpers are local CLI/TUI
        methods. A remote ``link.invoke`` must not reach the same files through
        a file tool: if a home directory is an allowed root, a ``trusted``
        invoke could otherwise persist ``{"mode": "auto"}`` and escalate from
        file-only auto-approval to unrestricted shell execution on the next
        ``reload_roots()``. Only the exact files are protected — a config path
        redirected next to a workspace must not block the workspace itself.
        Path errors are left to the handler so its public error contract stays
        unchanged.
        """
        protected = _protected_config_paths()
        if not protected:
            return
        for key in ("path", "src", "dst"):
            raw = params.get(key)
            if not isinstance(raw, str) or not raw.strip():
                continue
            try:
                target = self._resolve(raw).resolve()
            except ToolError:
                continue
            if target in protected:
                raise ToolError("config_path_forbidden")

    def _rel(self, path: Path) -> str:
        """Relative display path; absolute only if it is somehow outside all roots."""
        for root in self.allowed_roots:
            if self._is_relative_to(path, root):
                return str(path.relative_to(root))
        return str(path)

    @staticmethod
    def _relative(path: Path, workspace: Path) -> str:
        try:
            return str(path.relative_to(workspace))
        except ValueError:
            return str(path)

    def _read_bytes(self, path: Path) -> bytes:
        """Open a regular, non-symlink, single-link file without following it."""
        try:
            info = os.lstat(path)
        except OSError:
            raise ToolError("file_unreadable") from None
        if (
            stat.S_ISLNK(info.st_mode)
            or not stat.S_ISREG(info.st_mode)
            or info.st_nlink > 1
        ):
            raise ToolError("unsafe_file")
        flags = os.O_RDONLY | getattr(os, "O_NOFOLLOW", 0) | getattr(os, "O_CLOEXEC", 0)
        try:
            fd = os.open(path, flags)
        except OSError:
            raise ToolError("file_unreadable") from None
        owned = True
        try:
            opened = os.fstat(fd)
            if not stat.S_ISREG(opened.st_mode) or opened.st_nlink > 1:
                raise ToolError("unsafe_file")
            handle = os.fdopen(fd, "rb")
            owned = False
        except BaseException:
            if owned:
                with suppress(OSError):
                    os.close(fd)
            raise
        with handle:
            data = handle.read(MAX_FILE_BYTES + 1)
        if len(data) > MAX_FILE_BYTES:
            raise ToolError("file_too_large")
        return data

    def _read_bytes_cached(self, path: Path) -> bytes:
        try:
            info = os.lstat(path)
        except OSError:
            return self._read_bytes(path)
        hit = self._read_cache.get(str(path))
        if hit and hit[0] == info.st_mtime_ns and hit[1] == info.st_size:
            self._cache_hits += 1
            return hit[2]
        self._cache_misses += 1
        data = self._read_bytes(path)
        if len(self._read_cache) > 64:
            self._read_cache.clear()
        self._read_cache[str(path)] = (info.st_mtime_ns, info.st_size, data)
        return data

    def _invalidate_cache(self) -> None:
        self._read_cache.clear()

    @staticmethod
    def _compress_output(raw: bytes, label: str) -> tuple[str, dict[str, Any]]:
        if len(raw) <= MAX_OUTPUT_BYTES:
            return raw.decode("utf-8", "replace"), {"truncated": False, "bytes": len(raw)}
        spill = ""
        try:
            SPILL_DIR.mkdir(parents=True, exist_ok=True)
            fd, name = tempfile.mkstemp(prefix=label + "-", suffix=".log", dir=SPILL_DIR)
            with os.fdopen(fd, "wb") as handle:
                handle.write(raw)
            os.chmod(name, 0o600)
            spill = name
        except OSError:
            pass
        head = raw[:OUTPUT_HEAD_BYTES].decode("utf-8", "replace")
        tail = raw[-OUTPUT_TAIL_BYTES:].decode("utf-8", "replace")
        marker = f"\n...[bridge: {len(raw)} bytes total, middle omitted; full output: {spill or 'unavailable'}]...\n"
        return head + marker + tail, {"truncated": True, "bytes": len(raw), "spill_path": spill}

    def _write_bytes(self, path: Path, data: bytes) -> None:
        """Atomically replace a regular file via a random, private temp file."""
        if len(data) > MAX_WRITE_BYTES:
            raise ToolError("file_too_large")
        path.parent.mkdir(parents=True, exist_ok=True)
        mode = 0o600
        try:
            info = os.lstat(path)
        except FileNotFoundError:
            info = None
        except OSError:
            raise ToolError("file_unwritable") from None
        if info is not None:
            if (
                stat.S_ISLNK(info.st_mode)
                or not stat.S_ISREG(info.st_mode)
                or info.st_nlink > 1
            ):
                raise ToolError("unsafe_file")
            mode = stat.S_IMODE(info.st_mode)

        # mkstemp uses a random name with O_CREAT|O_EXCL (and O_NOFOLLOW where
        # supported): a planted symlink at a predictable temp name cannot be
        # followed or overwritten.
        fd, tmp = tempfile.mkstemp(prefix=".muse-", suffix=".tmp", dir=path.parent)
        owned = True
        try:
            os.set_inheritable(fd, False)
            opened = os.fstat(fd)
            if not stat.S_ISREG(opened.st_mode) or opened.st_nlink > 1:
                raise ToolError("unsafe_file")
            handle = os.fdopen(fd, "wb")
            owned = False
            with handle:
                handle.write(data)
                handle.flush()
                os.fsync(handle.fileno())
            # Re-check the destination immediately before the atomic replace.
            try:
                current = os.lstat(path)
            except FileNotFoundError:
                current = None
            if current is not None and (
                stat.S_ISLNK(current.st_mode)
                or not stat.S_ISREG(current.st_mode)
                or current.st_nlink > 1
            ):
                raise ToolError("unsafe_file")
            os.replace(tmp, path)
            os.chmod(path, mode)
            self._invalidate_cache()
        except BaseException:
            if owned:
                with suppress(OSError):
                    os.close(fd)
            with suppress(OSError):
                os.unlink(tmp)
            raise

    @staticmethod
    def _request_digest(command: str, params: dict[str, Any]) -> str:
        """Bind a grant to the exact tool plus its (local) parameters."""
        return hashlib.sha256(
            json.dumps([command, params], sort_keys=True, default=str).encode("utf-8")
        ).hexdigest()

    def _approval_detail(self, command: str, params: dict[str, Any]) -> str:
        """The real command/path a human must inspect, with secrets redacted.

        ``system.run`` shows the RESOLVED cwd: a human must see the directory the
        shell will actually use, not a raw ``.``/relative token that could bind
        to a different root (or the daemon's process cwd).
        """
        if command == "system.run":
            text = str(params.get("command", ""))[:2000]
            try:
                cwd_text = str(self._run_cwd(params))
            except ToolError:
                # Never echo the raw param here: it may be an outside location.
                cwd_text = "<invalid>"
            detail = f"shell command in {cwd_text}: {text}"
        elif command in {"code.write", "code.edit"}:
            target = str(params.get("path", ""))[:500]
            if command == "code.write":
                content = params.get("content")
                size = len(content.encode("utf-8")) if isinstance(content, str) else 0
                detail = f"write {target} ({size} bytes)"
            else:
                old = params.get("old_string")
                new = params.get("new_string")
                detail = (
                    f"edit {target} (old "
                    f"{len(old) if isinstance(old, str) else 0} chars -> new "
                    f"{len(new) if isinstance(new, str) else 0} chars)"
                )
        elif command in {"code.delete", "code.mkdir"}:
            verb = "delete" if command == "code.delete" else "mkdir"
            detail = f"{verb} {str(params.get('path', ''))[:500]}"
        elif command in {"code.rename", "code.copy"}:
            verb = "rename" if command == "code.rename" else "copy"
            src = str(params.get("src", ""))[:250]
            dst = str(params.get("dst", ""))[:250]
            detail = f"{verb} {src} -> {dst}"
        else:
            summary = ", ".join(
                f"{key}=<{type(value).__name__}>"
                for key, value in sorted(params.items())
            )[:1000]
            detail = f"{command}: {summary}"
        return redact_text(detail)

    async def _poll_approval(
        self, approval_id: str, digest: str, command: str
    ) -> str | None:
        """Wait for a decision; ``None`` means a verified grant."""
        loop = asyncio.get_running_loop()
        deadline = loop.time() + self._approval_wait_s
        while True:
            try:
                status = self._workflow.approval_status(approval_id, "device." + command)
            except Exception as exc:  # noqa: BLE001
                log.warning("approval status failed: %s", type(exc).__name__)
                return "approval_required"
            if status == "approved":
                getter = getattr(self._workflow, "approval_fingerprint", None)
                if not callable(getter):
                    log.warning("approval verification unavailable")
                    return "approval_required"
                try:
                    bound = getter(approval_id)
                except Exception as exc:  # noqa: BLE001
                    log.warning("approval verification failed: %s", type(exc).__name__)
                    return "approval_required"
                if bound != digest:
                    # A grant for another request must never execute this one.
                    return "fingerprint_mismatch"
                self._audit("device.approval_granted", {"approval_id": approval_id})
                return None
            if status in {"denied", "mismatch", "unknown"}:
                return "approval_denied"
            if loop.time() >= deadline:
                return "approval_timeout"
            await asyncio.sleep(0.01)

    async def _authorize(
        self, command: str, params: dict[str, Any], *, auto_grant: bool = False
    ) -> str | None:
        """Return ``None`` only for a verified grant or explicit ``auto`` mode.

        ``auto_grant`` in ``trusted`` mode still runs the normal request and
        fingerprint-bound approval, but decides locally. In ``auto`` mode no
        request is created at all: the persisted, operator-set mode is the
        decision. A remote invoke can never change the mode.
        """
        if self._approval_mode == "auto":
            # Content-free audit: no command text, argv, path or id is logged.
            self._audit("approval.auto_granted", {"action": "device." + command})
            return None
        if self._workflow is None:
            return "approval_required"
        digest = self._request_digest(command, params)
        detail = self._approval_detail(command, params)
        # A stale grant is never reused: a mismatch issues one fresh request.
        for _attempt in range(2):
            try:
                approval_id = self._workflow.request_approval(
                    "device." + command, detail=detail, fingerprint=digest
                )
            except Exception:  # noqa: BLE001 - never surface approval internals
                log.warning("approval request failed")
                return "approval_required"
            self._audit(
                "device.approval_requested",
                {"action": "device." + command, "approval_id": approval_id},
            )
            if auto_grant:
                try:
                    await self._workflow.approve(approval_id, "yes")
                except Exception as exc:  # noqa: BLE001 - never surface internals
                    log.warning("trusted auto-approval failed: %s", type(exc).__name__)
                    return "approval_required"
                # Content-free audit: id + action only, never detail or payload.
                self._audit(
                    "approval.auto_granted",
                    {"approval_id": approval_id, "action": "device." + command},
                )
            elif self._on_approval is not None:
                try:
                    outcome = self._on_approval(approval_id, command)
                    if hasattr(outcome, "__await__"):
                        await outcome
                except Exception as exc:  # noqa: BLE001 - a failure is a denial
                    log.warning("approval callback failed: %s", type(exc).__name__)
            verdict = await self._poll_approval(approval_id, digest, command)
            if verdict is None:
                return None
            if verdict in {"approval_denied", "approval_timeout", "approval_required"}:
                return verdict
        log.warning("approval fingerprint mismatch")
        return "approval_denied"

    async def approve(self, approval_id: str, decision: str) -> dict[str, Any]:
        """Grant or deny a pending device approval through the workflow."""
        if self._workflow is None:
            return {"approval_id": approval_id, "status": "unavailable"}
        return await self._workflow.approve(approval_id, decision)

    # -- tool implementations ------------------------------------------------

    @staticmethod
    async def _code_read(tools: DeviceTools, params: dict[str, Any]) -> dict[str, Any]:
        path = tools._resolve_file(params.get("path"))
        text = tools._read_bytes_cached(path).decode("utf-8", "replace")
        lines = text.splitlines()
        try:
            start = max(1, int(params.get("offset", 1)))
            limit = min(MAX_CODE_READ_LINES, max(1, int(params.get("limit", MAX_CODE_READ_LINES))))
        except (TypeError, ValueError):
            raise ToolError("invalid_argument") from None
        numbered: list[str] = []
        used = 0
        for index, line in enumerate(lines[start - 1 : start - 1 + limit]):
            entry = f"{start + index:6d}\t{line}"
            size = len(entry.encode("utf-8")) + 1
            if numbered and used + size > MAX_CODE_READ_BYTES:
                break
            numbered.append(entry); used += size
        result: dict[str, Any] = {"path": tools._rel(path), "total_lines": len(lines),
            "offset": start, "lines_returned": len(numbered), "content": "\n".join(numbered)}
        if start + len(numbered) - 1 < len(lines):
            result["next_offset"] = start + len(numbered)
            result["truncated"] = True
        return result

    @staticmethod
    async def _code_write(tools: DeviceTools, params: dict[str, Any]) -> dict[str, Any]:
        path = tools._resolve_file(params.get("path"))
        content = params.get("content")
        if not isinstance(content, str):
            raise ToolError("invalid_content")
        existed = path.exists()
        tools._write_bytes(path, content.encode("utf-8"))
        return {"path": tools._rel(path), "created": not existed}

    @staticmethod
    async def _code_edit(tools: DeviceTools, params: dict[str, Any]) -> dict[str, Any]:
        path = tools._resolve_file(params.get("path"))
        old = params.get("old_string")
        new = params.get("new_string")
        if not isinstance(old, str) or not old or not isinstance(new, str):
            raise ToolError("invalid_edit")
        text = tools._read_bytes(path).decode("utf-8", "replace")
        count = text.count(old)
        if not count:
            raise ToolError("old_string_not_found")
        if count > 1 and params.get("replace_all") is not True:
            raise ToolError("old_string_not_unique")
        after = text.replace(old, new) if params.get("replace_all") is True else text.replace(old, new, 1)
        if len(after.encode("utf-8")) > MAX_WRITE_BYTES:
            raise ToolError("file_too_large")
        tools._write_bytes(path, after.encode("utf-8"))
        return {
            "path": tools._rel(path),
            "replacements": count if params.get("replace_all") is True else 1,
        }

    @staticmethod
    async def _code_delete(tools: DeviceTools, params: dict[str, Any]) -> dict[str, Any]:
        path = tools._resolve_file(params.get("path"))
        tools._check_plain_file(path)
        try:
            os.unlink(path)
        except OSError:
            raise ToolError("file_unwritable") from None
        return {"path": tools._rel(path), "deleted": True}

    @staticmethod
    async def _code_rename(tools: DeviceTools, params: dict[str, Any]) -> dict[str, Any]:
        src = tools._resolve_file(params.get("src"))
        dst = tools._resolve_file(params.get("dst"))
        tools._check_plain_file(src)
        if src == dst:
            raise ToolError("same_path")
        with suppress(FileNotFoundError):
            if os.lstat(dst):
                raise ToolError("destination_exists")
        dst.parent.mkdir(parents=True, exist_ok=True)
        try:
            os.replace(src, dst)
        except OSError:
            raise ToolError("file_unwritable") from None
        return {"src": tools._rel(src), "dst": tools._rel(dst)}

    @staticmethod
    async def _code_mkdir(tools: DeviceTools, params: dict[str, Any]) -> dict[str, Any]:
        path = tools._resolve_file(params.get("path"))
        existed = path.is_dir()
        try:
            path.mkdir(parents=True, exist_ok=True)
        except OSError:
            raise ToolError("file_unwritable") from None
        return {"path": tools._rel(path), "created": not existed}

    @staticmethod
    async def _code_copy(tools: DeviceTools, params: dict[str, Any]) -> dict[str, Any]:
        src = tools._resolve_file(params.get("src"))
        dst = tools._resolve_file(params.get("dst"))
        data = tools._read_bytes(src)
        if src == dst:
            raise ToolError("same_path")
        with suppress(FileNotFoundError):
            if os.lstat(dst):
                raise ToolError("destination_exists")
        tools._write_bytes(dst, data)
        return {"src": tools._rel(src), "dst": tools._rel(dst), "bytes": len(data)}

    @staticmethod
    async def _file_info(tools: DeviceTools, params: dict[str, Any]) -> dict[str, Any]:
        path = tools._resolve(params.get("path"))
        missing = {
            "path": tools._rel(path),
            "exists": False,
            "is_dir": False,
            "is_file": False,
            "size": 0,
            "mode": "",
        }
        try:
            info = os.lstat(path)
        except FileNotFoundError:
            return missing
        except OSError:
            raise ToolError("file_unreadable") from None
        if stat.S_ISLNK(info.st_mode):
            raise ToolError("unsafe_file")
        return {
            "path": tools._rel(path),
            "exists": True,
            "is_dir": stat.S_ISDIR(info.st_mode),
            "is_file": stat.S_ISREG(info.st_mode),
            "size": info.st_size if stat.S_ISREG(info.st_mode) else 0,
            "mode": oct(stat.S_IMODE(info.st_mode)),
        }

    @staticmethod
    async def _file_read_base64(tools: DeviceTools, params: dict[str, Any]) -> dict[str, Any]:
        path = tools._resolve_file(params.get("path"))
        offset = params.get("offset", 0)
        length = params.get("length", 262144)
        if not isinstance(offset, int) or isinstance(offset, bool) or offset < 0:
            raise ToolError("invalid_argument")
        if not isinstance(length, int) or isinstance(length, bool) or not 1 <= length <= 262144:
            raise ToolError("invalid_argument")
        def read_chunk() -> tuple[bytes, int]:
            with open(path, "rb") as handle:
                size = os.fstat(handle.fileno()).st_size
                handle.seek(offset)
                return handle.read(length), size
        try:
            chunk, size = await asyncio.to_thread(read_chunk)
        except OSError:
            raise ToolError("file_unreadable") from None
        return {
            "path": tools._rel(path),
            "offset": offset,
            "length": len(chunk),
            "size": size,
            "eof": offset + len(chunk) >= size,
            "sha256": hashlib.sha256(chunk).hexdigest(),
            "base64": base64.b64encode(chunk).decode("ascii"),
        }

    @staticmethod
    async def _file_write_base64(tools: DeviceTools, params: dict[str, Any]) -> dict[str, Any]:
        path = tools._resolve_file(params.get("path"))
        raw = params.get("base64")
        offset = params.get("offset", 0)
        if not isinstance(raw, str) or len(raw) > 400000:
            raise ToolError("invalid_argument")
        if not isinstance(offset, int) or isinstance(offset, bool) or offset < 0:
            raise ToolError("invalid_argument")
        try:
            chunk = base64.b64decode(raw, validate=True)
        except Exception:
            raise ToolError("invalid_argument") from None
        if len(chunk) > 262144:
            raise ToolError("invalid_argument")
        def write_chunk() -> int:
            path.parent.mkdir(parents=True, exist_ok=True)
            if offset == 0:
                with open(path, "wb") as handle:
                    handle.write(chunk)
            else:
                current = path.stat().st_size if path.exists() else -1
                if current != offset:
                    raise ToolError("offset_mismatch")
                with open(path, "ab") as handle:
                    handle.write(chunk)
            return path.stat().st_size
        try:
            size = await asyncio.to_thread(write_chunk)
        except ToolError:
            raise
        except OSError:
            raise ToolError("file_unwritable") from None
        return {"path": tools._rel(path), "offset": offset, "written": len(chunk), "size": size, "sha256": hashlib.sha256(chunk).hexdigest()}

    @staticmethod
    async def _file_sha256(tools: DeviceTools, params: dict[str, Any]) -> dict[str, Any]:
        path = tools._resolve_file(params.get("path"))
        def digest() -> tuple[str, int]:
            hasher = hashlib.sha256()
            size = 0
            with open(path, "rb") as handle:
                while True:
                    block = handle.read(1024 * 1024)
                    if not block:
                        break
                    size += len(block)
                    hasher.update(block)
            return hasher.hexdigest(), size
        try:
            sha256, size = await asyncio.to_thread(digest)
        except OSError:
            raise ToolError("file_unreadable") from None
        return {"path": tools._rel(path), "size": size, "sha256": sha256}

    @staticmethod
    async def _git_run(
        tools: DeviceTools, params: dict[str, Any], argv: tuple[str, ...]
    ) -> dict[str, Any]:
        cwd = tools._resolve(params.get("path", "."))
        if not cwd.is_dir():
            raise ToolError("invalid_directory")
        return await tools._run_argv(argv, cwd, GIT_TIMEOUT_S)

    @staticmethod
    async def _git_status(tools: DeviceTools, params: dict[str, Any]) -> dict[str, Any]:
        return await DeviceTools._git_run(
            tools,
            params,
            ("git", *GIT_SAFE_CONFIG, "--no-optional-locks", "status", "--short"),
        )

    @staticmethod
    async def _git_diff(tools: DeviceTools, params: dict[str, Any]) -> dict[str, Any]:
        return await DeviceTools._git_run(
            tools,
            params,
            ("git", *GIT_SAFE_CONFIG, "--no-optional-locks", "diff", "--stat"),
        )

    @staticmethod
    async def _code_search(tools: DeviceTools, params: dict[str, Any]) -> dict[str, Any]:
        root = tools._resolve(params.get("path", "."))
        if not root.is_dir():
            raise ToolError("invalid_directory")
        query = params.get("query")
        if not isinstance(query, str) or not query or len(query) > 512:
            raise ToolError("invalid_pattern")
        # Preferred path: ripgrep's engine is linear-time, so a catastrophic
        # regex cannot stall the daemon. This is exactly the fixed argv of the
        # auto-allowed ``rg`` system.run form: no shell and no caller flags.
        argv: tuple[str, ...] = ("rg", "--color", "never", "--no-heading", "-n")
        if params.get("ignore_case") is True:
            argv += ("-i",)
        argv += ("-e", query, "--", str(root))
        try:
            result = await tools._run_argv(argv, root, LIST_TIMEOUT_S)
        except ToolError as exc:
            if exc.code != "command_unavailable":
                raise
            return await asyncio.to_thread(tools._search_sync, params)
        exit_code = result.get("exit_code")
        if exit_code is not None and exit_code not in (0, 1):
            # rg uses 2 for a malformed pattern; keep the fixed error contract.
            raise ToolError("invalid_pattern")
        limit = min(MAX_SEARCH_RESULTS, max(1, int(params.get("limit", MAX_SEARCH_RESULTS))))
        matches: list[dict[str, Any]] = []
        for row in result.get("stdout", "").splitlines():
            parts = row.split(":", 2)
            if len(parts) != 3 or not parts[1].isdigit():
                continue
            raw_path, number, text = parts
            matches.append({
                "path": tools._rel(Path(raw_path)),
                "line": int(number),
                "text": text[:MAX_SEARCH_LINE_CHARS],
            })
            if len(matches) >= limit:
                break
        return {
            "count": len(matches),
            "matches": matches,
            "truncated": (
                len(matches) >= limit
                or bool(result.get("killed"))
                or bool(result.get("truncated"))
            ),
        }

    def _search_sync(self, params: dict[str, Any]) -> dict[str, Any]:
        """Bounded in-process fallback for hosts without ripgrep.

        ``regex`` enforces a hard per-line timeout, unlike ``re``; lines are
        truncated first and the global deadline is checked on every iteration.
        """
        root = self._resolve(params.get("path", "."))
        if not root.is_dir():
            raise ToolError("invalid_directory")
        query = params.get("query")
        if not isinstance(query, str) or not query or len(query) > 512:
            raise ToolError("invalid_pattern")
        if regex is None:
            raise ToolError("search_unavailable")
        flags = regex.IGNORECASE if params.get("ignore_case") is True else 0
        try:
            compiled = regex.compile(query, flags)
        except regex.error:
            raise ToolError("invalid_pattern") from None
        limit = min(MAX_SEARCH_RESULTS, max(1, int(params.get("limit", MAX_SEARCH_RESULTS))))
        deadline = time.monotonic() + LIST_TIMEOUT_S
        matches: list[dict[str, Any]] = []
        truncated = False
        scanned = 0
        for dirpath, dirnames, filenames in os.walk(root, followlinks=False):
            if time.monotonic() > deadline:
                truncated = True
                break
            dirnames[:] = [
                name for name in dirnames if not os.path.islink(os.path.join(dirpath, name))
            ]
            for name in filenames:
                full = Path(dirpath) / name
                try:
                    self._resolve(str(full))
                except ToolError:
                    continue
                scanned += 1
                if scanned > MAX_SCAN_FILES or time.monotonic() > deadline:
                    truncated = True
                    break
                try:
                    text = self._read_bytes(full).decode("utf-8", "replace")
                except ToolError:
                    continue
                for number, line in enumerate(text.splitlines(), 1):
                    if time.monotonic() > deadline:
                        truncated = True
                        break
                    # Truncate before matching so one huge line cannot consume
                    # the whole search budget.
                    haystack = line[:MAX_SEARCH_LINE_CHARS]
                    try:
                        hit = compiled.search(haystack, timeout=SEARCH_LINE_TIMEOUT_S)
                    except regex.TimeoutError:
                        hit = None
                    if hit is None:
                        continue
                    matches.append({
                        "path": self._rel(full),
                        "line": number,
                        "text": haystack,
                    })
                    if len(matches) >= limit:
                        truncated = True
                        break
                if truncated:
                    break
            if truncated:
                break
        return {"count": len(matches), "matches": matches, "truncated": truncated}

    @staticmethod
    async def _code_list(tools: DeviceTools, params: dict[str, Any]) -> dict[str, Any]:
        return await asyncio.to_thread(DeviceTools._list_sync, tools, params)

    @staticmethod
    def _list_sync(tools: DeviceTools, params: dict[str, Any]) -> dict[str, Any]:
        root = tools._resolve(params.get("path", "."))
        if not root.is_dir():
            raise ToolError("invalid_directory")
        pattern = params.get("pattern", "*")
        if not isinstance(pattern, str) or len(pattern) > 512:
            raise ToolError("invalid_pattern")
        grep = params.get("grep")
        regex: re.Pattern[str] | None = None
        if grep is not None:
            if not isinstance(grep, str) or len(grep) > 512:
                raise ToolError("invalid_pattern")
            flags = re.IGNORECASE if params.get("ignore_case") is True else 0
            try:
                regex = re.compile(grep, flags)
            except re.error:
                raise ToolError("invalid_pattern") from None
        limit = min(1000, max(1, int(params.get("limit", 200))))
        deadline = time.monotonic() + LIST_TIMEOUT_S
        matched: list[str] = []
        truncated = False
        scanned = 0
        for dirpath, dirnames, filenames in os.walk(root, followlinks=False):
            dirnames[:] = [
                name for name in dirnames if not os.path.islink(os.path.join(dirpath, name))
            ]
            for name in filenames:
                full = Path(dirpath) / name
                relative = tools._rel(full)
                if not (
                    fnmatch.fnmatch(name, pattern) or fnmatch.fnmatch(relative, pattern)
                ):
                    continue
                try:
                    tools._resolve(str(full))
                except ToolError:
                    continue
                scanned += 1
                if scanned > MAX_SCAN_FILES or time.monotonic() > deadline:
                    truncated = True
                    break
                if regex is not None:
                    try:
                        text = tools._read_bytes(full).decode("utf-8", "replace")
                    except ToolError:
                        continue
                    if regex.search(text) is None:
                        continue
                matched.append(relative)
                if len(matched) >= limit:
                    truncated = True
                    break
            if truncated:
                break
        return {"count": len(matched), "matches": matched, "truncated": truncated}

    @staticmethod
    def _timeout_seconds(params: dict[str, Any]) -> float:
        """Read timeout_ms/timeout_s; values over 120 s need approval at dispatch."""
        if "timeout_s" in params:
            raw = params["timeout_s"]
            divisor = 1.0
        else:
            raw = params.get("timeout_ms", DEFAULT_SHELL_TIMEOUT_S * 1000)
            divisor = 1000.0
        if isinstance(raw, bool) or not isinstance(raw, (int, float)):
            raise ToolError("invalid_timeout")
        return min(MAX_COMMAND_TIMEOUT_S, max(1.0, float(raw) / divisor))

    @staticmethod
    def _check_plain_file(path: Path) -> None:
        """Reject symlinks, hardlinks, directories and oversized files."""
        try:
            info = os.lstat(path)
        except OSError:
            raise ToolError("file_unreadable") from None
        if (
            stat.S_ISLNK(info.st_mode)
            or not stat.S_ISREG(info.st_mode)
            or info.st_nlink > 1
            or info.st_size > MAX_FILE_BYTES
        ):
            raise ToolError("unsafe_file")

    def _parse_safe_run(self, command: Any, params: dict[str, Any]) -> _SafeCommand | None:
        """Match an exact read-only form, or return ``None`` (approval required).

        The grammar is fixed: no shell is involved, argv is produced by
        ``shlex.split``, every path token is resolved against an allowed root,
        and a longer timeout, pty or background mode always falls back to the
        approved path. A parse failure is deliberately not fatal here: dispatch
        treats it as 'not safe', so the human still sees the original command.
        """
        if not isinstance(command, str) or not command.strip() or len(command) > MAX_COMMAND_CHARS:
            return None
        if params.get("pty") is True or params.get("background") is True:
            return None
        try:
            if self._timeout_seconds(params) > SHELL_TIMEOUT_S:
                return None
        except ToolError:
            return None
        if any(char in SHELL_METACHARS for char in command):
            return None
        try:
            argv = shlex.split(command, posix=True)
        except ValueError:
            return None
        if not argv or any(not token or "\x00" in token for token in argv):
            return None
        if any(any(char in SHELL_METACHARS for char in token) for token in argv):
            return None

        name = argv[0]
        rest = list(argv[1:])

        def base() -> Path:
            # Same primary-workspace resolution as the executed command, so an
            # auto-allowed read form can never bind to a different directory.
            return self._run_cwd(params)

        if name == "pwd" and not rest:
            return _SafeCommand("pwd", ("pwd",))
        if name == "ls":
            flags: tuple[str, ...] = ()
            if rest and rest[0] in SAFE_LS_FLAGS:
                flags = (rest[0],)
                rest = rest[1:]
            if len(rest) > 1 or any(token.startswith("-") for token in rest):
                return None
            targets = (str(self._resolve(rest[0], base=base())),) if rest else ()
            return _SafeCommand("ls", ("ls", *flags, *targets))
        if name == "cat" and len(rest) == 1 and not rest[0].startswith("-"):
            target = self._resolve_file(rest[0], base=base())
            self._check_plain_file(target)
            return _SafeCommand("cat", ("cat", str(target)))
        if name == "git" and rest == ["status"]:
            return _SafeCommand(
                "git_status",
                ("git", *GIT_SAFE_CONFIG, "--no-optional-locks", "status", "--short"),
            )
        if name == "git" and rest == ["diff", "--stat"]:
            return _SafeCommand(
                "git_diff_stat",
                ("git", *GIT_SAFE_CONFIG, "--no-optional-locks", "diff", "--stat"),
            )
        if name in {"whoami", "hostname", "date", "uptime"} and not rest:
            return _SafeCommand(name, (name,))
        if name == "uname" and rest in ([], ["-a"], ["-srm"]):
            return _SafeCommand("uname", ("uname", *rest))
        if name == "df" and rest in ([], ["-h"]):
            return _SafeCommand("df", ("df", *rest, str(base())))
        if name == "free" and rest in ([], ["-h"], ["-m"]):
            return _SafeCommand("free", ("free", *rest))
        if name == "git" and rest[:2] == ["log", "--oneline"] and len(rest) in (2, 3):
            n = "20"
            if len(rest) == 3:
                if not rest[2].startswith("-") or not rest[2][1:].isdigit():
                    return None
                n = str(min(100, max(1, int(rest[2][1:]))))
            return _SafeCommand("git_log", ("git", *GIT_SAFE_CONFIG, "--no-optional-locks", "log", "--oneline", f"-{n}"))
        if name == "git" and rest in (["branch", "--show-current"], ["rev-parse", "--short", "HEAD"]):
            return _SafeCommand("git_branch", ("git", *GIT_SAFE_CONFIG, "--no-optional-locks", *rest))
        if name in {"wc", "head", "tail"} and len(rest) == 1 and not rest[0].startswith("-"):
            target = self._resolve_file(rest[0], base=base())
            self._check_plain_file(target)
            argv = {"wc": ("wc", "-l", str(target)), "head": ("head", "-n", "100", str(target)), "tail": ("tail", "-n", "100", str(target))}[name]
            return _SafeCommand(name, argv)
        if name in {"id", "groups", "nproc", "arch", "tty"} and not rest:
            return _SafeCommand(name, (name,))
        if name == "ss" and rest in ([], ["-tlnp"], ["-tln"], ["-ulnp"]):
            return _SafeCommand("ss", ("ss", *rest))
        if name in {"stat", "file"} and len(rest) == 1 and not rest[0].startswith("-"):
            target = self._resolve_file(rest[0], base=base())
            return _SafeCommand(name, (name, "--", str(target)) if name == "stat" else (name, str(target)))
        if name == "du" and rest[:1] == ["-sh"] and len(rest) == 2 and not rest[1].startswith("-"):
            target = self._resolve(rest[1], base=base())
            return _SafeCommand("du", ("du", "-sh", "--", str(target)))
        if name == "ps" and rest in (["aux"], ["-ef"]):
            return _SafeCommand("ps", ("ps", *rest))
        if name == "rg" and len(rest) == 2:
            pattern, raw_path = rest
            if not pattern or len(pattern) > 256 or raw_path.startswith("-"):
                return None
            target = self._resolve(raw_path, base=base())
            return _SafeCommand(
                "rg",
                ("rg", "--color", "never", "--no-heading", "-n", "-e", pattern, "--", str(target)),
            )
        return None

    @staticmethod
    def _child_env() -> dict[str, str]:
        env = dict(os.environ)
        env.update({"LC_ALL": "C", "GIT_TERMINAL_PROMPT": "0", "GIT_OPTIONAL_LOCKS": "0"})
        return env

    @staticmethod
    async def _collect_stream(stream: asyncio.StreamReader | None, cap: int) -> bytes:
        """Read a pipe to EOF, retaining at most ``cap`` bytes."""
        if stream is None:
            return b""
        output = bytearray()
        while True:
            chunk = await stream.read(4096)
            if not chunk:
                break
            room = cap - len(output)
            if room > 0:
                output.extend(chunk[:room])
        return bytes(output)

    @classmethod
    async def _run_argv(
        cls, argv: tuple[str, ...] | list[str], cwd: Path, timeout_s: float
    ) -> dict[str, Any]:
        """Run an allowlisted argv without a shell, with capped I/O and a deadline."""
        try:
            process = await asyncio.create_subprocess_exec(
                *argv,
                cwd=str(cwd),
                env=cls._child_env(),
                stdout=asyncio.subprocess.PIPE,
                stderr=asyncio.subprocess.PIPE,
                **BackgroundShells._flags(),
            )
        except FileNotFoundError:
            raise ToolError("command_unavailable") from None
        except OSError:
            raise ToolError("command_failed") from None
        killed = False
        out_task = asyncio.create_task(cls._collect_stream(process.stdout, SHELL_OUTPUT_CAP))
        err_task = asyncio.create_task(cls._collect_stream(process.stderr, SHELL_OUTPUT_CAP))
        try:
            async with asyncio.timeout(timeout_s):
                await asyncio.gather(process.wait(), out_task, err_task)
        except TimeoutError:
            killed = True
        finally:
            cancel_exc: BaseException | None = None
            try:
                await cls._reap_shielded(process)
            except asyncio.CancelledError as exc:
                cancel_exc = exc
            for task in (out_task, err_task):
                if not task.done():
                    task.cancel()
                    with suppress(asyncio.CancelledError, Exception):
                        await task
            if cancel_exc is not None:
                raise cancel_exc

        def collected(task: asyncio.Task[bytes]) -> bytes:
            if task.done() and not task.cancelled():
                with suppress(Exception):
                    return task.result()
            return b""

        stdout = collected(out_task)
        stderr = collected(err_task)
        return {
            "exit_code": process.returncode,
            "stdout": DeviceTools._compress_output(stdout, "stdout")[0],
            "stderr": DeviceTools._compress_output(stderr, "stderr")[0],
            "killed": killed,
            "truncated": len(stdout) >= SHELL_OUTPUT_CAP or len(stderr) >= SHELL_OUTPUT_CAP,
        }

    @staticmethod
    def _read_master(master_fd: int, cap: int, stop: threading.Event) -> bytes:
        """Drain a pty master from a thread; ``stop`` ends the poll loop."""
        import select  # noqa: PLC0415 - POSIX-only pty support

        output = bytearray()
        while not stop.is_set():
            try:
                ready, _, _ = select.select([master_fd], [], [], 0.1)
                if not ready:
                    continue
                chunk = os.read(master_fd, 4096)
            except (OSError, ValueError):
                break
            if not chunk:
                break
            room = cap - len(output)
            if room > 0:
                output.extend(chunk[:room])
        return bytes(output)

    @classmethod
    async def _run_pty(cls, command: str, cwd: Path, timeout_s: float) -> dict[str, Any]:
        """Attach a shell to a pty, read via asyncio with bounded output."""
        import pty  # noqa: PLC0415 - POSIX-only pty support

        master_fd, slave_fd = pty.openpty()
        stop = threading.Event()
        process: asyncio.subprocess.Process | None = None
        reader: asyncio.Task[bytes] | None = None
        killed = False
        output = b""
        try:
            os.set_inheritable(master_fd, False)
            os.set_inheritable(slave_fd, False)
            process = await asyncio.create_subprocess_exec(
                "sh",
                "-c",
                command,
                cwd=str(cwd),
                stdin=slave_fd,
                stdout=slave_fd,
                stderr=slave_fd,
                env=cls._child_env(),
                **BackgroundShells._flags(),
            )
            with suppress(OSError):
                os.close(slave_fd)
            slave_fd = -1
            reader = asyncio.create_task(
                asyncio.to_thread(cls._read_master, master_fd, SHELL_OUTPUT_CAP, stop)
            )
            try:
                async with asyncio.timeout(timeout_s):
                    await process.wait()
            except TimeoutError:
                killed = True
            if reader is not None:
                with suppress(TimeoutError):
                    output = await asyncio.wait_for(reader, 2.0)
        finally:
            stop.set()
            cancel_exc: BaseException | None = None
            try:
                if process is not None and process.returncode is None:
                    try:
                        await cls._reap_shielded(process)
                    except asyncio.CancelledError as exc:
                        cancel_exc = exc
                if reader is not None:
                    # stop.set() makes the polling thread exit within 0.1 s;
                    # wait for it before closing the fd it selects on. A second
                    # cancellation lands here during that wait: swallow it so
                    # the nested finally below still closes both fds.
                    try:
                        if not reader.done():
                            with suppress(TimeoutError):
                                await asyncio.wait_for(asyncio.shield(reader), 2.0)
                        if not reader.done():
                            reader.cancel()
                            with suppress(asyncio.CancelledError, Exception):
                                await reader
                    except (asyncio.CancelledError, TimeoutError):
                        pass
            finally:
                with suppress(OSError):
                    os.close(master_fd)
                if slave_fd != -1:
                    with suppress(OSError):
                        os.close(slave_fd)
            if cancel_exc is not None:
                raise cancel_exc
        exit_code = process.returncode if process is not None else None
        return {
            "exit_code": exit_code,
            "stdout": DeviceTools._compress_output(output, "pty")[0],
            "stderr": "",
            "killed": killed,
            "pty": True,
        }

    @staticmethod
    async def _reap_process(process: asyncio.subprocess.Process) -> None:
        """Always SIGTERM, then SIGKILL, then reap a process group."""
        if process.returncode is not None:
            return
        BackgroundShells._terminate(process, signal.SIGTERM)
        try:
            async with asyncio.timeout(3):
                await process.wait()
        except TimeoutError:
            BackgroundShells._terminate(process, getattr(signal, "SIGKILL", signal.SIGTERM))
            with suppress(Exception):  # noqa: BLE001 - best effort on shutdown
                async with asyncio.timeout(5):
                    await process.wait()

    @classmethod
    async def _reap_shielded(cls, process: asyncio.subprocess.Process) -> None:
        """Reap even when the caller was cancelled; never leave an orphan."""
        if process.returncode is not None:
            return
        reaper = asyncio.create_task(cls._reap_process(process))
        try:
            await asyncio.shield(reaper)
        except asyncio.CancelledError:
            with suppress(asyncio.CancelledError):
                await asyncio.wait({reaper})
            raise

    @staticmethod
    async def _run_once(command: str, cwd: Path, timeout_s: float) -> dict[str, Any]:
        process = await asyncio.create_subprocess_exec(
            "sh",
            "-c",
            command,
            cwd=str(cwd),
            stdout=asyncio.subprocess.PIPE,
            stderr=asyncio.subprocess.PIPE,
            **BackgroundShells._flags(),
        )
        killed = False
        # Never use communicate() here: it buffers the child's entire output in
        # memory before the [:MAX_OUTPUT_BYTES] slice, so an approved (or auto)
        # command such as `yes` could exhaust the daemon within its timeout.
        # Collect through the same capped readers as _run_argv instead.
        out_task = asyncio.create_task(
            DeviceTools._collect_stream(process.stdout, SHELL_OUTPUT_CAP)
        )
        err_task = asyncio.create_task(
            DeviceTools._collect_stream(process.stderr, SHELL_OUTPUT_CAP)
        )
        try:
            async with asyncio.timeout(timeout_s):
                await asyncio.gather(process.wait(), out_task, err_task)
        except TimeoutError:
            killed = True
        finally:
            # Cancellation, transport failure and timeout all reach this block:
            # the child group is terminated and awaited in a shielded task so a
            # cancelled caller cannot leave an orphan behind.
            cancel_exc: BaseException | None = None
            try:
                await DeviceTools._reap_shielded(process)
            except asyncio.CancelledError as exc:
                cancel_exc = exc
            for task in (out_task, err_task):
                if not task.done():
                    task.cancel()
                    with suppress(asyncio.CancelledError, Exception):
                        await task
            if cancel_exc is not None:
                raise cancel_exc

        def collected(task: asyncio.Task[bytes]) -> bytes:
            if task.done() and not task.cancelled():
                with suppress(Exception):
                    return task.result()
            return b""

        stdout = collected(out_task)
        stderr = collected(err_task)
        return {
            "exit_code": process.returncode,
            "stdout": DeviceTools._compress_output(stdout, "stdout")[0],
            "stderr": DeviceTools._compress_output(stderr, "stderr")[0],
            "killed": killed,
            "truncated": len(stdout) > MAX_OUTPUT_BYTES or len(stderr) > MAX_OUTPUT_BYTES,
            "output_meta": {"stdout": DeviceTools._compress_output(stdout, "run-stdout")[1]},
        }

    @staticmethod
    async def _system_run(tools: DeviceTools, params: dict[str, Any]) -> dict[str, Any]:
        command = params.get("command")
        if not isinstance(command, str) or not command.strip():
            raise ToolError("invalid_command")
        if len(command) > MAX_COMMAND_CHARS:
            raise ToolError("command_too_large")
        cwd = tools._run_cwd(params)
        timeout_s = tools._timeout_seconds(params)
        safe = tools._parse_safe_run(command, params)
        if safe is not None:
            # Exact read-only form: no shell, no approval, fixed argv.
            return await tools._run_argv(safe.argv, cwd, timeout_s)
        if params.get("background") is True:
            started = await tools._shells.start(command, cwd, timeout_s=timeout_s)
            first = await tools._shells.output(started["id"])
            return {**started, **first, "hint": "use shell.output / shell.kill"}
        if params.get("pty") is True:
            return await tools._run_pty(command, cwd, timeout_s)
        return await tools._run_once(command, cwd, timeout_s)

    @staticmethod
    async def _shell_output(tools: DeviceTools, params: dict[str, Any]) -> dict[str, Any]:
        wait_s = min(30, max(0, int(params.get("wait_s", 0))))
        since = max(0, int(params.get("since", 0)))
        return await tools._shells.output(
            params.get("shell_id"), since=since, wait_s=wait_s
        )

    @staticmethod
    async def _shell_kill(tools: DeviceTools, params: dict[str, Any]) -> dict[str, Any]:
        return await tools._shells.kill(params.get("shell_id"))

    @staticmethod
    async def _shell_list(tools: DeviceTools, _params: dict[str, Any]) -> dict[str, Any]:
        return {"shells": tools._shells.all()}

    @staticmethod
    async def _shell_pause(tools: DeviceTools, params: dict[str, Any]) -> dict[str, Any]:
        return await tools._shells.pause(params.get("shell_id"))

    @staticmethod
    async def _shell_resume(tools: DeviceTools, params: dict[str, Any]) -> dict[str, Any]:
        return await tools._shells.resume(params.get("shell_id"))

    @staticmethod
    async def _bridge_health(tools: DeviceTools, _params: dict[str, Any]) -> dict[str, Any]:
        return {
            "ok": True,
            "approval_mode": tools._approval_mode,
            "roots": len(tools.allowed_roots),
            "commands": len(DEFAULT_COMMANDS),
            "shells_running": sum(1 for sh in tools._shells.all() if sh.get("running")),
            "uptime_s": int(time.monotonic() - tools._started_at),
            "cache": {"entries": len(tools._read_cache), "hits": tools._cache_hits, "misses": tools._cache_misses},
            "limits": {"code_read_lines": MAX_CODE_READ_LINES, "code_read_bytes": MAX_CODE_READ_BYTES, "max_file_bytes": MAX_FILE_BYTES,
                       "max_output_bytes": MAX_OUTPUT_BYTES, "max_shells": MAX_SHELLS,
                       "shell_timeout_s": SHELL_TIMEOUT_S, "max_timeout_s": MAX_COMMAND_TIMEOUT_S,
                       "approval_wait_s": tools._approval_wait_s},
            "pty": "supported",
        }

    @staticmethod
    async def _system_info(tools: DeviceTools, _params: dict[str, Any]) -> dict[str, Any]:
        info: dict[str, Any] = {
            "os": platform.system(), "kernel": platform.release(), "arch": platform.machine(),
            "python": platform.python_version(), "cpu_count": os.cpu_count(),
        }
        with suppress(OSError, AttributeError):
            info["loadavg"] = [round(x, 2) for x in os.getloadavg()]
        with suppress(OSError):
            mem = {}
            for line in Path("/proc/meminfo").read_text().splitlines()[:3]:
                k, _, v = line.partition(":")
                mem[k.strip()] = v.strip()
            info["memory"] = mem
        with suppress(OSError):
            up = float(Path("/proc/uptime").read_text().split()[0])
            info["uptime_s"] = int(up)
        with suppress(OSError):
            du = shutil.disk_usage(tools.workspace)
            info["disk_workspace"] = {"total": du.total, "used": du.used, "free": du.free}
        return info

    @staticmethod
    async def _git_log(tools: DeviceTools, params: dict[str, Any]) -> dict[str, Any]:
        cwd = tools._resolve(params.get("path", ".")) if params.get("path") else tools.workspace
        if not cwd.is_dir():
            raise ToolError("invalid_directory")
        try:
            n = min(100, max(1, int(params.get("limit", 20))))
        except (TypeError, ValueError):
            raise ToolError("invalid_limit") from None
        return await tools._run_argv(
            ("git", *GIT_SAFE_CONFIG, "--no-optional-locks", "log", "--oneline", f"-{n}"), cwd, GIT_TIMEOUT_S)

    @staticmethod
    async def _git_branch(tools: DeviceTools, params: dict[str, Any]) -> dict[str, Any]:
        cwd = tools._resolve(params.get("path", ".")) if params.get("path") else tools.workspace
        if not cwd.is_dir():
            raise ToolError("invalid_directory")
        branch = await tools._run_argv(
            ("git", *GIT_SAFE_CONFIG, "--no-optional-locks", "branch", "--show-current"), cwd, GIT_TIMEOUT_S)
        head = await tools._run_argv(
            ("git", *GIT_SAFE_CONFIG, "--no-optional-locks", "rev-parse", "--short", "HEAD"), cwd, GIT_TIMEOUT_S)
        return {"branch": branch["stdout"].strip(), "head": head["stdout"].strip(),
                "exit_code": branch["exit_code"]}

    @staticmethod
    async def _shell_write(tools: DeviceTools, params: dict[str, Any]) -> dict[str, Any]:
        text = params.get("text")
        if not isinstance(text, str):
            raise ToolError("invalid_input")
        return await tools._shells.write(params.get("shell_id"), text, eof=params.get("eof") is True)

    _BATCH_READONLY = frozenset({
        "code.read", "code.list", "code.search", "file.info", "file.sha256",
        "file.read_base64", "git.status", "git.diff", "git.log", "git.branch",
        "bridge.health", "system.info", "shell.list", "shell.output", "activity.list",
        "process.list", "file.search", "net.check", "pkg.info",
    })

    @staticmethod
    async def _device_batch(tools: DeviceTools, params: dict[str, Any]) -> dict[str, Any]:
        calls = params.get("calls")
        if not isinstance(calls, list) or not calls or len(calls) > 20:
            raise ToolError("invalid_batch")
        results = []
        for call in calls:
            if not isinstance(call, dict) or call.get("command") not in DeviceTools._BATCH_READONLY:
                results.append({"ok": False, "error": "batch_readonly_only"})
                continue
            sub = call.get("params") if isinstance(call.get("params"), dict) else {}
            try:
                results.append({"ok": True, "command": call["command"],
                                "payload": await _HANDLERS[call["command"]](tools, sub)})
            except ToolError as exc:
                results.append({"ok": False, "command": call["command"], "error": exc.code})
        return {"count": len(results), "results": results}

    @staticmethod
    async def _process_list(tools: DeviceTools, params: dict[str, Any]) -> dict[str, Any]:
        try:
            limit = min(200, max(1, int(params.get("limit", 50))))
        except (TypeError, ValueError):
            raise ToolError("invalid_argument") from None
        needle = str(params.get("filter", "")).lower()
        result = await tools._run_argv(("ps", "-eo", "pid=,ppid=,%cpu=,%mem=,comm="), tools.workspace, 10.0)
        procs = []
        for line in result["stdout"].splitlines():
            parts = line.split(None, 4)
            if len(parts) < 5 or (needle and needle not in parts[4].lower()):
                continue
            procs.append({"pid": int(parts[0]), "ppid": int(parts[1]), "cpu": parts[2], "mem": parts[3], "comm": parts[4]})
            if len(procs) >= limit:
                break
        return {"count": len(procs), "processes": procs}

    @staticmethod
    async def _process_kill(tools: DeviceTools, params: dict[str, Any]) -> dict[str, Any]:
        pid = params.get("pid")
        if not isinstance(pid, int) or isinstance(pid, bool) or pid <= 1:
            raise ToolError("invalid_pid")
        if pid in {os.getpid(), os.getppid()}:
            raise ToolError("refusing_self_kill")
        sig_name = str(params.get("signal", "TERM")).upper()
        if sig_name not in {"TERM", "KILL", "INT", "HUP"}:
            raise ToolError("invalid_signal")
        try:
            os.kill(pid, getattr(signal, "SIG" + sig_name))
        except ProcessLookupError:
            raise ToolError("no_such_process") from None
        except PermissionError:
            raise ToolError("permission_denied") from None
        tools._audit("process.kill", {"pid": pid, "signal": sig_name})
        return {"pid": pid, "signal": sig_name, "sent": True}

    @staticmethod
    async def _file_search(tools: DeviceTools, params: dict[str, Any]) -> dict[str, Any]:
        query = params.get("query")
        if not isinstance(query, str) or not query or len(query) > 512:
            raise ToolError("invalid_query")
        target = tools._resolve(params.get("path", ".")) if params.get("path") else tools.workspace
        try:
            limit = min(500, max(1, int(params.get("limit", 200))))
        except (TypeError, ValueError):
            raise ToolError("invalid_argument") from None
        argv = ["rg", "--color", "never", "--no-heading", "-n", "--max-count", "20"]
        if params.get("ignore_case") is True:
            argv.append("-i")
        argv += ["-e", query, "--", str(target)]
        result = await tools._run_argv(tuple(argv), tools.workspace, 30.0)
        matches = []
        for line in result["stdout"].splitlines():
            m = re.match(r"^(.*?):(\d+):(.*)$", line)
            if m:
                matches.append({"path": m.group(1), "line": int(m.group(2)), "text": m.group(3)[:2000]})
            if len(matches) >= limit:
                break
        return {"count": len(matches), "matches": matches, "exit_code": result["exit_code"]}

    @staticmethod
    async def _net_check(tools: DeviceTools, params: dict[str, Any]) -> dict[str, Any]:
        host, port = params.get("host"), params.get("port")
        if not isinstance(host, str) or not re.fullmatch(r"[A-Za-z0-9._-]{1,253}", host):
            raise ToolError("invalid_host")
        if not isinstance(port, int) or isinstance(port, bool) or not 1 <= port <= 65535:
            raise ToolError("invalid_port")
        try:
            timeout = min(5.0, max(0.1, float(params.get("timeout_s", 2.0))))
        except (TypeError, ValueError):
            raise ToolError("invalid_argument") from None
        def probe() -> dict[str, Any]:
            started = time.monotonic()
            try:
                with socket.create_connection((host, port), timeout=timeout):
                    return {"host": host, "port": port, "open": True, "latency_ms": int((time.monotonic()-started)*1000)}
            except OSError as exc:
                return {"host": host, "port": port, "open": False, "error": type(exc).__name__}
        return await asyncio.to_thread(probe)

    @staticmethod
    async def _pkg_info(tools: DeviceTools, params: dict[str, Any]) -> dict[str, Any]:
        name = params.get("name")
        if not isinstance(name, str) or not re.fullmatch(r"[A-Za-z0-9][A-Za-z0-9._+-]{0,127}", name):
            raise ToolError("invalid_package")
        info: dict[str, Any] = {"name": name, "binary": shutil.which(name) or ""}
        for argv in (("dpkg-query","-W","-f=${Package} ${Version} ${Status}",name),("pacman","-Q",name),("rpm","-q",name)):
            if not shutil.which(argv[0]):
                continue
            result = await tools._run_argv(argv, tools.workspace, 10.0)
            info.update({"manager": argv[0], "installed": result["exit_code"]==0, "detail": result["stdout"].strip()[:500]})
            break
        else:
            info.update({"manager": "", "installed": bool(info["binary"]), "detail": ""})
        return info

    _BATCH_WRITE = frozenset({"code.write","code.edit","code.delete","code.rename","code.mkdir","code.copy","file.write_base64"})

    @staticmethod
    async def _device_batch_write(tools: DeviceTools, params: dict[str, Any]) -> dict[str, Any]:
        calls = params.get("calls")
        if not isinstance(calls, list) or not calls or len(calls) > 20:
            raise ToolError("invalid_batch")
        for call in calls:
            if not isinstance(call, dict) or call.get("command") not in DeviceTools._BATCH_WRITE:
                raise ToolError("batch_write_file_tools_only")
            tools._assert_config_not_targeted(call.get("params") if isinstance(call.get("params"), dict) else {})
        results = []
        for call in calls:
            sub = call.get("params") if isinstance(call.get("params"), dict) else {}
            try:
                results.append({"ok": True, "command": call["command"], "payload": await _HANDLERS[call["command"]](tools, sub)})
            except ToolError as exc:
                results.append({"ok": False, "command": call["command"], "error": exc.code})
        tools._invalidate_cache()
        return {"count": len(results), "results": results}

    @staticmethod
    async def _screen_capture(tools: DeviceTools, params: dict[str, Any]) -> dict[str, Any]:
        raw = params.get("path")
        if isinstance(raw, str) and raw.strip():
            path = tools._resolve_file(raw)
        else:
            stamp = time.strftime("%Y%m%d-%H%M%S")
            path = tools.workspace / ".muse-screenshots" / f"shot-{stamp}.png"
        path.parent.mkdir(parents=True, exist_ok=True)
        if shutil.which("spectacle"):
            argv = ("spectacle", "-b", "-n", "-o", str(path))
        elif shutil.which("grim"):
            argv = ("grim", str(path))
        else:
            raise ToolError("command_unavailable")
        result = await tools._run_argv(argv, tools.workspace, 20.0)
        if result["exit_code"] != 0 or not path.exists():
            raise ToolError("capture_failed")
        tools._audit("screen.capture", {"bytes": path.stat().st_size})
        return {"path": tools._rel(path), "bytes": path.stat().st_size}

    @staticmethod
    async def _activity_list(tools: DeviceTools, params: dict[str, Any]) -> dict[str, Any]:
        task_id = params.get("task_id") if isinstance(params.get("task_id"), str) else None
        return {"config": tools.activity.config(),
                "events": tools.activity.timeline(task_id, params.get("limit", 100))}

    @staticmethod
    async def _activity_pause(tools: DeviceTools, _params: dict[str, Any]) -> dict[str, Any]:
        cfg = tools.activity.update_config(paused=True)
        for shell in tools._shells.all():
            if shell.get("running") and not shell.get("paused"):
                await tools._shells.pause(shell["id"])
        return {"config": cfg}

    @staticmethod
    async def _activity_resume(tools: DeviceTools, _params: dict[str, Any]) -> dict[str, Any]:
        cfg = tools.activity.update_config(paused=False)
        for shell in tools._shells.all():
            if shell.get("running") and shell.get("paused"):
                await tools._shells.resume(shell["id"])
        return {"config": cfg}

    @staticmethod
    async def _activity_config(tools: DeviceTools, params: dict[str, Any]) -> dict[str, Any]:
        changes = {k: params[k] for k in ("proactive_read_only", "local_opt_in", "approval_instructions") if k in params}
        if not changes:
            return {"config": tools.activity.config()}
        try:
            return {"config": tools.activity.update_config(**changes)}
        except ValueError:
            raise ToolError("invalid_autonomy") from None

    @staticmethod
    async def _activity_correct(tools: DeviceTools, params: dict[str, Any]) -> dict[str, Any]:
        try:
            return tools.activity.correct(str(params.get("task_id", "")), str(params.get("text", "")))
        except ValueError:
            raise ToolError("invalid_correction") from None

    # -- dispatch ------------------------------------------------------------

    async def dispatch(
        self, command: str, params: dict[str, Any] | None = None, *, invoke_id: str | None = None
    ) -> dict[str, Any]:
        """Return ``{ok, payload}`` or ``{ok: False, error}``; never raw text."""
        started = time.monotonic()
        # Defensive fallback: a config write from another local process (or a
        # missed handler notification) is picked up before any tool runs.
        self.reload_roots()
        handler = _HANDLERS.get(command) if isinstance(command, str) else None
        # A remote invoke may not name an approval id/fingerprint: the only
        # trusted id is the one request_approval() created locally above.
        arguments = {
            key: value
            for key, value in (params.items() if isinstance(params, dict) else [])
            if key not in _REMOTE_APPROVAL_KEYS
        }
        result: dict[str, Any]
        proactive = arguments.pop("proactive", False) is True
        cfg = self.activity.config()
        control = command in {"activity.list", "activity.pause", "activity.resume",
                              "activity.config", "activity.correct",
                              "shell.list", "shell.output", "shell.pause",
                              "bridge.health", "system.info", "device.batch"}
        task_id = invoke_id or (command if isinstance(command, str) else "unknown")
        if command != "activity.list":
            self.activity.record(task_id, "started", command=str(command))
        if handler is None:
            result = {"ok": False, "error": "unknown_command"}
        elif not cfg["local_opt_in"] and not control:
            result = {"ok": False, "error": "local_opt_in_required"}
        elif cfg["paused"] and not control:
            result = {"ok": False, "error": "paused"}
        elif proactive and cfg["proactive_read_only"] and command in _MUTATING and not (
            command == "system.run" and self._parse_safe_run(arguments.get("command"), arguments) is not None
        ):
            result = {"ok": False, "error": "proactive_read_only"}
        else:
            try:
                needs_approval = command in _MUTATING
                if command == "activity.config" and not any(
                    k in arguments for k in ("proactive_read_only", "local_opt_in", "approval_instructions")
                ):
                    needs_approval = False  # plain get
                auto_form = ""
                if command == "system.run":
                    try:
                        safe = self._parse_safe_run(arguments.get("command"), arguments)
                    except ToolError:
                        safe = None
                    needs_approval = safe is None
                    if safe is not None:
                        auto_form = safe.form
                if needs_approval:
                    # Local-only config is never a remote invoke target, in any
                    # mode: the approval mode and roots stay operator-controlled.
                    self._assert_config_not_targeted(arguments)
                    auto_grant = self._approval_mode == "auto" or (
                        self._approval_mode == "trusted"
                        and self._trusted_allows(command, arguments)
                    )
                    denial = await self._authorize(
                        command, arguments, auto_grant=auto_grant
                    )
                    if denial is not None:
                        result = {"ok": False, "error": denial}
                    else:
                        result = {"ok": True, "payload": await handler(self, arguments)}
                else:
                    if auto_form:
                        # Content-free audit: only the form identifier, never argv.
                        self._audit("command.auto_allowed", {"tool": command, "form": auto_form})
                    result = {"ok": True, "payload": await handler(self, arguments)}
            except ToolError as exc:
                result = {"ok": False, "error": exc.code}
            except asyncio.CancelledError:
                raise
            except Exception as exc:  # noqa: BLE001 - a leaky error must not reach Muse
                log.error("device tool failed: %s", type(exc).__name__)
                result = {"ok": False, "error": "command_failed"}
        if command != "activity.list":
            self.activity.record(task_id, "completed" if result.get("ok") else "failed",
                                 command=str(command),
                                 status="ok" if result.get("ok") else str(result.get("error", "error")))
        self._audit(
            "device.tool",
            {
                "invoke": self._audit_id(invoke_id),
                "command": command if isinstance(command, str) else "invalid",
                "ok": bool(result.get("ok")),
                "duration_ms": int((time.monotonic() - started) * 1000),
            },
        )
        return result

    async def close(self) -> None:
        await self._shells.close_all()


_HANDLERS: dict[str, Handler] = {
    "code.read": DeviceTools._code_read,
    "code.write": DeviceTools._code_write,
    "code.edit": DeviceTools._code_edit,
    "code.delete": DeviceTools._code_delete,
    "code.rename": DeviceTools._code_rename,
    "code.mkdir": DeviceTools._code_mkdir,
    "code.copy": DeviceTools._code_copy,
    "code.search": DeviceTools._code_search,
    "code.list": DeviceTools._code_list,
    "file.info": DeviceTools._file_info,
    "file.read_base64": DeviceTools._file_read_base64,
    "file.write_base64": DeviceTools._file_write_base64,
    "file.sha256": DeviceTools._file_sha256,
    "git.status": DeviceTools._git_status,
    "git.diff": DeviceTools._git_diff,
    "system.run": DeviceTools._system_run,
    "shell.output": DeviceTools._shell_output,
    "shell.kill": DeviceTools._shell_kill,
    "shell.list": DeviceTools._shell_list,
    "shell.pause": DeviceTools._shell_pause,
    "shell.resume": DeviceTools._shell_resume,
    "bridge.health": DeviceTools._bridge_health,
    "system.info": DeviceTools._system_info,
    "git.log": DeviceTools._git_log,
    "git.branch": DeviceTools._git_branch,
    "shell.write": DeviceTools._shell_write,
    "device.batch": DeviceTools._device_batch,
    "process.list": DeviceTools._process_list,
    "process.kill": DeviceTools._process_kill,
    "file.search": DeviceTools._file_search,
    "net.check": DeviceTools._net_check,
    "pkg.info": DeviceTools._pkg_info,
    "device.batch_write": DeviceTools._device_batch_write,
    "screen.capture": DeviceTools._screen_capture,
    "activity.list": DeviceTools._activity_list,
    "activity.pause": DeviceTools._activity_pause,
    "activity.resume": DeviceTools._activity_resume,
    "activity.config": DeviceTools._activity_config,
    "activity.correct": DeviceTools._activity_correct,
}


__all__ = [
    "BackgroundShells",
    "DEFAULT_COMMANDS",
    "MUTATING_COMMANDS",
    "TRUSTED_AUTO_FILE_TOOLS",
    "DeviceTools",
    "ToolError",
    "APPROVAL_MODES",
    "DEFAULT_APPROVAL_MODE",
    "load_approval_mode",
    "save_approval_mode",
    "load_workspace_roots",
]
