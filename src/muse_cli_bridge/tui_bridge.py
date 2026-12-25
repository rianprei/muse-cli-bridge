"""JSON-lines bridge core for the pro TUI.

Wire protocol (identical to upstream ``muse_cli.bridge``): one JSON object per
line in, one out::

    {"id": 1, "method": "voices", "params": {...}}
    {"id": 1, "result": {...}}          # success
    {"id": 1, "error": {...}}           # failure

Several methods are handled locally: the protocol controls (``initialize``,
``ping``, ``shutdown``), the four first-boot upstream names that are *not*
``muse-cli`` subcommands (``connect``, ``sessions``, ``open``, ``login``), the
Task 4 workflow methods (``event_log``, ``replay``, ``plan``, ``grill`` and,
when an engine is configured, ``goal``) and the Task 5 agent methods
(approvals, background agents, worktrees and memory). ``send`` is also local
when an engine is configured: the real ``muse-cli`` child never imports our
NoiseEngine, so delegating chat would make the gateway (and its auto-wake)
unreachable from the TUI. Without an engine, ``send`` keeps its documented CLI
delegation fallback. Every mutating action is gated behind an explicit,
request-bound approval; without a workflow the bridge fails closed and delegates
nothing. Every other known method is delegated to a CLI runner. The default
runner uses ``asyncio.create_subprocess_exec`` with an explicit allowlist and
never a shell. An injected runner (``cli_runner=``) is the offline test seam.

Real ``muse-cli`` read commands print a JSON *array* on stdout (not an object).
The runner accepts both an object and an array and wraps arrays with the key
the TUI consumes (see ``ARRAY_WRAPPERS``).

No secret, stderr text or raw exception message is ever placed in a response,
error or log. Responses are sanitised before they leave :meth:`TuiBridge.handle`.
"""

from __future__ import annotations

import asyncio
import hashlib
import json
import math
import re
import subprocess
import sys
import time
from contextlib import suppress
from pathlib import Path
from typing import Any

from .models import ChatRequest, Engine
from .sanitize import sanitize as _sanitize
from .workflow import (
    DEFAULT_EVENT_LOG_PATH,
    MAX_PAYLOAD_BYTES,
    EventLog,
    PayloadTooLarge,
    Workflow,
)

# The full 46-command surface: the 24 names advertised by upstream
# ``muse_cli.bridge.METHODS``, the 18 added for the pro TUI (including the
# ``raw`` gateway escape hatch) and the 4 workflow names added for Task 4.
# (``goal`` is already one of the upstream 24 but is answered locally when an
# engine is configured; see ``_handle_workflow``.)
UPSTREAM_METHODS: tuple[str, ...] = (
    "connect", "login", "sessions", "open", "history", "send", "new_chat",
    "session_op", "status", "feed", "feed_react", "goals", "goal", "ideas",
    "idea", "idea_exec", "tasks", "task_runs", "email", "email_thread",
    "files", "download", "ping", "shutdown",
)
EXTRA_METHODS: tuple[str, ...] = (
    "voices", "voice", "peers", "unread", "seen", "wake", "export_data",
    "task_run", "feed_prompt", "session_start", "session_rename",
    "session_pin", "session_unpin", "session_archive", "session_unarchive",
    "session_delete", "watch", "raw",
    # Task 4 workflow methods (handled locally, never delegated to a child).
    "event_log", "replay", "plan", "grill",
)

# Task 5: approvals, background agents, worktrees and memory. All are answered
# by hidden local handlers and never delegated to a CLI child.
AGENT_METHODS: tuple[str, ...] = (
    "request_approval", "approve", "background", "cancel_agent",
    "remember", "recall", "worktree",
)

# Device daemon methods are LOCAL and HIDDEN: they are intentionally absent
# from METHODS (and therefore from the palette), but the TUI calls them by name
# for the right-panel approvals and the status-bar device indicator.
DEVICE_METHODS: tuple[str, ...] = (
    "device_status", "device_approvals", "device_approve",
    # Wave 2: the Configurações panel manages the daemon's workspace roots.
    "device.workspaces", "device.workspaces.add", "device.workspaces.remove",
    # Wave 3: explicit opt-in approval posture (on-request / trusted).
    "device.mode",
)
DEVICE_LOCAL = frozenset(DEVICE_METHODS)

METHODS: tuple[str, ...] = UPSTREAM_METHODS + EXTRA_METHODS + AGENT_METHODS

# Workflow names answered by hidden local handlers. ``goal`` is already in
# UPSTREAM_METHODS; without a configured engine it keeps its legacy CLI
# delegation so existing callers are unaffected.
WORKFLOW_METHODS: tuple[str, ...] = ("event_log", "replay", "plan", "grill", "goal")
WORKFLOW_LOCAL = frozenset(WORKFLOW_METHODS)
AGENT_LOCAL = frozenset(AGENT_METHODS)

# First-boot upstream names that are protocol concerns, not CLI commands. The
# real ``muse-cli`` has no ``connect``/``sessions``/``open``/``login``
# subcommands: delegating them made the pro TUI fail before its first frame.
# They are answered locally and are deliberately absent from DELEGABLE.
BOOTSTRAP_LOCAL: frozenset[str] = frozenset({"connect", "sessions", "open", "login"})

# Python bridge method name -> real ``muse-cli`` command name. The legacy
# upstream names are included: they use snake_case in the bridge but kebab-case
# on the real CLI, so a pass-through would never spawn a working command.
# Names absent from this table are passed through unchanged.
COMMANDS: dict[str, str] = {
    # 18 names added for the pro TUI.
    "export_data": "export-data",
    "task_run": "task-run",
    "feed_prompt": "feed-prompt",
    "session_start": "session-start",
    "session_rename": "session-rename",
    "session_pin": "session-pin",
    "session_unpin": "session-unpin",
    "session_archive": "session-archive",
    "session_unarchive": "session-unarchive",
    "session_delete": "session-delete",
    # Legacy 24 upstream names with a distinct CLI spelling.
    "new_chat": "session-start",
    "feed_react": "feed-react",
    "idea_exec": "idea-exec",
    "task_runs": "task-runs",
    "email_thread": "email-thread",
}
# Four commands from the 42-command inventory have no first-class bridge method:
# ``feed_status``, ``email_message``, ``email_attachment`` and ``update``. They
# are reachable through the ``raw`` gateway (e.g. ``feed.status``,
# ``email.messages.get``, ``email.attachment.get`` and ``config.update``). The
# README/design inventory documents this; do not add a mapping here for a name
# that is not in METHODS (it would be dead code that can never be delegated).

# ``session_op`` is dynamic: the request's ``op`` selects one of these CLI
# commands. Any other value is rejected with a fixed error (never interpolated
# into an argv item).
SESSION_OPS: frozenset[str] = frozenset(
    {"rename", "pin", "unpin", "archive", "unarchive", "delete"}
)

# Real ``muse-cli`` read commands emit a JSON array where the TUI expects an
# object with a named collection. Keyed by the *snake_case* method/command name;
# a kebab-case CLI name is normalised before lookup. Anything unrecognised is
# wrapped as ``items`` so a new CLI command degrades gracefully instead of
# turning a successful read into a delegation error.
ARRAY_WRAPPERS: dict[str, str] = {
    "feed": "units",
    "goals": "goals",
    "ideas": "ideas",
    "tasks": "tasks",
    "task_runs": "runs",
    "history": "messages",
    "files": "files",
    "email": "threads",
    "voices": "voices",
    "sessions": "sessions",
}


def _wrap_cli_array(command: str, value: list) -> dict:
    """Wrap a CLI JSON array into the protocol shape the TUI consumes."""
    key = ARRAY_WRAPPERS.get(command.replace("-", "_"), "items")
    return {key: value}

# Methods answered without delegating to the CLI. The first-boot names, Task 4
# workflow names and Task 5 agent names are included so downstream checkers see
# the real local surface.
LOCAL_METHODS = (
    frozenset({"initialize", "ping", "shutdown"})
    | BOOTSTRAP_LOCAL
    | WORKFLOW_LOCAL
    | AGENT_LOCAL
    # Device names are hidden from METHODS/palette but are still answered
    # locally; a downstream checker must not mistake one for a CLI call.
    | DEVICE_LOCAL
)

# Mutating bridge actions must be explicitly approved (default ``on-request``)
# before the runner is allowed to execute them. A non-GET ``raw`` is mutating.
MUTATING_METHODS = frozenset({"idea_exec", "task_run", "session_delete", "download"})

# Verb values that are safe/idempotent; anything else on a raw call is treated
# as mutating and gated behind an approval.
_SAFE_HTTP_VERBS = frozenset({"GET", "HEAD", "OPTIONS"})

# Names ``handle`` may delegate. Workflow/agent names are intercepted by local
# handlers before this check (except legacy ``goal`` with no engine); the four
# first-boot names are protocol-only and never reach a runner. ``send`` stays
# here on purpose: with an engine it is handled locally, without one this set
# is the documented CLI fallback.
DELEGABLE = frozenset(METHODS) - BOOTSTRAP_LOCAL

# Upper bound on a delegated child's communicate() call. Without it a hung
# child would block the bridge forever; see CliRunner.run's cleanup path.
DEFAULT_RUN_TIMEOUT = 30.0

# Engine chat is streamed inside this process on the same request loop as every
# other frame. Without a bound, an engine that never finishes a stream wedges
# the whole bridge (including ping and shutdown).
DEFAULT_CHAT_TIMEOUT = 120.0

# A raw frame becomes one argv item per body/param. Rejecting oversized payloads
# before the spawn keeps a hostile frame from exhausting memory or tripping
# ARG_MAX inside create_subprocess_exec (where the error would be opaque).
MAX_RAW_PAYLOAD_BYTES = MAX_PAYLOAD_BYTES

# Values for the upstream ``ready`` startup event: {"event": "ready",
# "data": {"version": str, "demo": bool}}. The vendored TUI consumes both.
BRIDGE_VERSION = "0.1.0"
DEMO = False

# Fixed, content-free error objects. Never echo request data, stderr or an
# exception message into one of these.
BAD_REQUEST = {"kind": "bad_request", "message": "invalid request"}
UNKNOWN_METHOD = {"kind": "bad_request", "message": "unknown method"}
DELEGATION_FAILED = {"kind": "delegation", "message": "command failed"}
WORKFLOW_UNAVAILABLE = {"kind": "workflow", "message": "workflow unavailable"}
APPROVAL_UNAVAILABLE = {"kind": "approval", "message": "approval unavailable"}
EVENT_TOO_LARGE = {"kind": "bad_request", "message": "event too large"}
DEVICE_UNAVAILABLE = {"kind": "device", "message": "device unavailable"}
DEVICE_INVALID = {"kind": "bad_request", "message": "invalid device request"}
DEVICE_UNKNOWN_APPROVAL = {"kind": "bad_request", "message": "unknown approval"}
# Fixed workspace errors. A rejected path is never echoed back (it may carry a
# token or a private location); only these constant objects leave the bridge.
WORKSPACE_INVALID = {"kind": "bad_request", "message": "invalid workspace path"}
WORKSPACE_ROOT_FORBIDDEN = {
    "kind": "bad_request",
    "message": "filesystem root requires force",
}
WORKSPACE_CONFIG_INVALID = {"kind": "bad_request", "message": "invalid workspace config"}
APPROVAL_MODE_INVALID = {"kind": "bad_request", "message": "invalid approval mode"}
_WORKSPACE_ERRORS: dict[str, dict[str, str]] = {
    "invalid_workspace_path": WORKSPACE_INVALID,
    "invalid_workspace": WORKSPACE_INVALID,
    "workspace_root_forbidden": WORKSPACE_ROOT_FORBIDDEN,
    "insecure_workspace_config": WORKSPACE_CONFIG_INVALID,
    "invalid_workspace_config": WORKSPACE_CONFIG_INVALID,
    "invalid_approval_mode": APPROVAL_MODE_INVALID,
}

# Local audit event emitted when a raw gateway method is not in the allowlist.
RAW_REJECTED_EVENT = "raw.rejected"

_SAFE_APPROVAL_ID = re.compile(r"apr-[0-9]{1,12}\Z")
_APPROVAL_DECISIONS = frozenset({
    "approve", "approved", "allow", "yes", "y",
    "deny", "denied", "reject", "rejected", "no", "n",
})
_SAFE_COMMAND = re.compile(r"[a-z][a-z0-9_-]*\Z")
_SAFE_FLAG = re.compile(r"[A-Za-z0-9_-]+\Z")
# Gateway method names are dotted (e.g. ``chat.history``).
_SAFE_GATEWAY_METHOD = re.compile(r"[a-z][a-z0-9_.-]*\Z")

# The vendored copy of the upstream gateway route table (402 methods). Loading
# it is offline and read-only; a missing/corrupt file simply yields no known
# methods, so no raw call is ever trusted by accident.
_ROUTES_PATH = Path(__file__).resolve().parent / "engines" / "assets" / "routes.json"


def _load_gateway_methods() -> frozenset[str]:
    """Load the set of gateway methods ``raw`` is allowed to call."""
    try:
        data = json.loads(_ROUTES_PATH.read_text(encoding="utf-8"))
    except (OSError, ValueError):
        return frozenset()
    if not isinstance(data, list):
        return frozenset()
    return frozenset(
        route["method"]
        for route in data
        if isinstance(route, dict) and isinstance(route.get("method"), str)
    )


GATEWAY_METHODS: frozenset[str] = _load_gateway_methods()


def _load_gateway_http_methods() -> dict[str, str]:
    """Map each gateway method to its route-table HTTP verb (upper-cased).

    The vendored table uses the ``http`` key; ``httpMethod`` is also accepted
    for forward compatibility. A missing/corrupt table yields an empty map, so
    every raw method is treated as mutating (fail closed).
    """
    try:
        data = json.loads(_ROUTES_PATH.read_text(encoding="utf-8"))
    except (OSError, ValueError):
        return {}
    if not isinstance(data, list):
        return {}
    result: dict[str, str] = {}
    for route in data:
        if not isinstance(route, dict):
            continue
        method = route.get("method")
        if not isinstance(method, str):
            continue
        verb = route.get("httpMethod", route.get("http", ""))
        result[method] = verb.upper() if isinstance(verb, str) else ""
    return result


GATEWAY_HTTP_METHODS: dict[str, str] = _load_gateway_http_methods()


class BadRequest(Exception):
    """Invalid frame or disallowed command (message is never surfaced)."""


class InvalidRawTimeout(BadRequest):
    """A raw timeout failed validation (message is never surfaced)."""


class UnknownDeviceApproval(BadRequest):
    """The named approval is no longer pending."""


class WorkspaceError(BadRequest):
    """A workspace config failure; ``code`` selects a fixed, secret-free error."""

    def __init__(self, code: str) -> None:
        super().__init__(code)
        self.code = code


class DelegationError(Exception):
    """A delegated CLI call failed (message is never surfaced)."""


def _is_mutating_raw(params: Any, http_methods: dict[str, str] | None = None) -> bool:
    """Decide raw mutability from the route table, never from the caller alone.

    The gateway method's registered HTTP verb is authoritative: GET/HEAD are
    read-only, everything else (and any unknown method or missing table entry)
    is mutating. A caller-supplied ``http_method``/``verb`` may only *add*
    mutability; it can never downgrade a mutating route to "safe".
    """
    verbs = GATEWAY_HTTP_METHODS if http_methods is None else http_methods
    if not isinstance(params, dict):
        return True
    target = params.get("method")
    route_verb = verbs.get(target) if isinstance(target, str) else None
    mutating = route_verb not in _SAFE_HTTP_VERBS

    caller_verb = params.get("http_method", params.get("verb"))
    inner = params.get("params")
    if caller_verb is None and isinstance(inner, dict):
        caller_verb = inner.get("http_method", inner.get("verb"))
    if isinstance(caller_verb, str) and caller_verb.strip().upper() not in _SAFE_HTTP_VERBS:
        mutating = True
    return mutating


def _approval_fingerprint(method: str, params: dict) -> str:
    """Canonical SHA-256 of ``{method, params}`` after shared sanitisation.

    ``approval_id`` is control metadata, not part of the request, so it is
    excluded: the digest must stay stable between the initial request and the
    approved retry that carries the id. Keys are sorted and secret-bearing
    mapping keys are dropped by the shared sanitizer before hashing.
    """
    request_params = {k: v for k, v in params.items() if k != "approval_id"}
    canonical = _sanitize({"method": method, "params": request_params})
    blob = json.dumps(
        canonical, ensure_ascii=False, sort_keys=True, separators=(",", ":"), default=str
    )
    return hashlib.sha256(blob.encode("utf-8")).hexdigest()


def _args_from(params: Any) -> list[str]:
    """Turn a params object into shell-free argv flags."""
    if not isinstance(params, dict):
        return []
    args: list[str] = []
    for key, value in params.items():
        if not isinstance(key, str) or not _SAFE_FLAG.match(key):
            continue
        if value is None:
            args.append(f"--{key}")
        elif isinstance(value, bool):
            args.append(f"--{key}={'true' if value else 'false'}")
        elif isinstance(value, (str, int, float)):
            args.append(f"--{key}={value}")
        else:
            args.append(f"--{key}={json.dumps(value, ensure_ascii=False)}")
    return args


class CliRunner:
    """Default runner: execute an allowlisted command without a shell.

    ``stderr`` is sent to ``DEVNULL`` so a child's diagnostic text (which may
    contain credentials) can never be captured, logged or returned. Successful
    JSON stdout becomes a bridge result: an object passes through, while an
    array is wrapped by :data:`ARRAY_WRAPPERS` (real ``muse-cli`` read commands
    print arrays). ``communicate()`` is time-bounded and, on timeout or
    cancellation, the child is killed and reaped so no orphan survives.
    """

    def __init__(
        self,
        *,
        bin: str = "muse-cli",
        allowlist: frozenset[str] | tuple[str, ...] | None = None,
        timeout: float = DEFAULT_RUN_TIMEOUT,
    ) -> None:
        self.bin = bin
        if allowlist is None:
            # COMMAND values and the dynamic session-<op> commands are the real
            # argv[1]; the snake_case METHODS were only ever bridge names. The
            # old allowlist (METHODS alone) rejected every mapped command.
            allowlist = (
                frozenset(METHODS)
                | frozenset(COMMANDS.values())
                | frozenset(f"session-{op}" for op in SESSION_OPS)
            )
        self.allowlist = frozenset(allowlist)
        self.timeout = timeout

    async def run(
        self, command: str, args: list[str], timeout: float | None = None
    ) -> dict:
        """Run one allowlisted command, bounded by *timeout* or the runner default.

        ``raw`` passes its own validated timeout here: the runner's default is a
        safety ceiling for ordinary methods, not a silent cap on a caller's
        explicitly requested (and validated) raw timeout.
        """
        if command not in self.allowlist:
            raise BadRequest("command not allowed")
        argv = [self.bin, command, *args]
        proc = await asyncio.create_subprocess_exec(
            *argv,
            stdout=asyncio.subprocess.PIPE,
            stderr=asyncio.subprocess.DEVNULL,
        )
        try:
            # A hung child must not block forever, and a cancelled caller must
            # not leave an orphan. Both paths kill + reap before propagating.
            stdout, _ = await asyncio.wait_for(
                proc.communicate(), timeout=timeout or self.timeout
            )
        except BaseException:
            try:
                proc.kill()
            except ProcessLookupError:
                pass  # already exited; wait() still reaps it
            await proc.wait()
            raise
        if proc.returncode != 0:
            raise DelegationError("command failed")
        try:
            raw = stdout.decode("utf-8", "replace") if isinstance(stdout, bytes) else stdout
            data = json.loads(raw)
        except (ValueError, UnicodeDecodeError):
            raise DelegationError("command failed") from None
        if isinstance(data, list):
            return _wrap_cli_array(command, data)
        if not isinstance(data, dict):
            raise DelegationError("command failed")
        return data


class TuiBridge:
    """Async JSON-lines request handler with safe CLI delegation."""

    def __init__(
        self,
        *,
        engine: Engine | None = None,
        cli_runner: Any | None = None,
        gateway_methods: frozenset[str] | None = None,
        event_log: EventLog | None = None,
        workflow: Workflow | None = None,
        event_log_path: Path | None = None,
        event_sink: Any | None = None,
        device_tools: Any | None = None,
        chat_timeout: float = DEFAULT_CHAT_TIMEOUT,
    ) -> None:
        self._engine = engine
        self._event_log = event_log
        self._workflow = workflow
        self._event_log_path = event_log_path or DEFAULT_EVENT_LOG_PATH
        self._custom_runner = cli_runner is not None
        self._runner: Any = cli_runner if self._custom_runner else CliRunner()
        # Offline tests inject a sample of the 402 gateway methods; production
        # uses the full set loaded from the vendored routes.json.
        self._gateway_methods = (
            GATEWAY_METHODS if gateway_methods is None else frozenset(gateway_methods)
        )
        self._shutdown = False
        self._closed = False
        # Unsolicited upstream events (message/draft/thinking/idle) use the same
        # channel as responses. Tests inject a sink instead of capturing stdout.
        self._event_sink = event_sink
        self._local_trace_task: asyncio.Task[None] | None = None
        self._chat_seq = 0
        self._chat_timeout = chat_timeout
        # Highest seq we have pushed for this chat. History is the primary
        # floor, but a lagging/failed history read must not reuse a seq we
        # already emitted (the TUI merges rows by seq).
        self._last_emitted_seq = 0
        # Set by the local ``open`` handler; the pro TUI's selected session.
        self._open_session_id: str | None = None
        # Live device tools of the embedded daemon; workspace mutations reload
        # their allowlist immediately instead of waiting for a restart.
        self._device_tools = device_tools
        # Rejected methods are recorded without request data (the raw escape
        # hatch appends a ``raw.rejected`` entry here).
        self.events: list[tuple[str, dict]] = []

    def attach_device_tools(self, tools: Any) -> None:
        """Bind the embedded daemon's tool instance after bridge construction."""
        self._device_tools = tools
        self._local_trace_task: asyncio.Task[None] | None = None

    def push_trace(self, row: dict) -> None:
        """Mirror one projected live event to the TUI (trace mode only).

        The row is projected to fixed, short fields by the engine and sanitized
        again here. No exception value, payload or credential reaches a frame.
        """
        if not isinstance(row, dict):
            return
        self._push("trace", {"source": "gateway", "row": _sanitize(row)})

    def start_local_trace(self) -> None:
        """Tail the local device audit log and mirror new rows as trace events."""
        if self._local_trace_task is not None:
            return

        async def loop() -> None:
            seq = 0
            while not self._shutdown and not self._closed:
                await asyncio.sleep(0.5)
                try:
                    rows = self._get_event_log().replay(after_seq=seq)
                except Exception:  # noqa: BLE001 - audit tail is best effort
                    continue
                for item in rows:
                    candidate = item.get("seq") if isinstance(item, dict) else None
                    if isinstance(candidate, int) and not isinstance(candidate, bool):
                        seq = max(seq, candidate)
                    kind = str(item.get("kind", ""))[:80] if isinstance(item, dict) else ""
                    payload = item.get("payload") if isinstance(item, dict) else {}
                    self._push(
                        "trace",
                        {
                            "source": "device",
                            "row": _sanitize(
                                {
                                    "event": kind,
                                    "seq": seq,
                                    "detail": str(payload)[:240] if isinstance(payload, dict) else "",
                                }
                            ),
                        },
                    )

        self._local_trace_task = asyncio.create_task(loop(), name="muse-local-trace")

    def _push(self, event: str, data: dict) -> None:
        """Emit one upstream event frame, sanitised, on the protocol channel."""
        frame = {"event": event, "data": _sanitize(data)}
        if self._event_sink is not None:
            try:
                self._event_sink(frame)
            except (BrokenPipeError, ValueError):
                self._shutdown = True
        else:
            self._emit_safe(frame)

    def _emit_safe(self, obj: dict) -> None:
        """Emit a frame; a closed stdout is shutdown, not an error response.

        A broken pipe raised from inside ``handle`` would otherwise be caught
        by its generic ``except Exception`` and converted into an error frame,
        which is then emitted again on the same dead pipe. Stop the loop at the
        source instead; ``run``'s ``finally`` still closes the engine.
        """
        try:
            self._emit(obj)
        except (BrokenPipeError, ValueError):
            self._shutdown = True

    def _next_seq(self) -> int:
        self._chat_seq += 1
        return self._chat_seq

    # -- workflow helpers ----------------------------------------------------

    def _get_event_log(self) -> EventLog:
        """Return the injected log, or lazily open the default 0600 log."""
        if self._event_log is None:
            self._event_log = EventLog(self._event_log_path)
        return self._event_log

    def _workflow_or_none(self) -> Workflow | None:
        """Return a workflow only when an engine (or an injected one) exists."""
        if self._workflow is not None:
            return self._workflow
        if self._engine is None:
            return None
        self._workflow = Workflow(self._engine, self._get_event_log())
        return self._workflow

    async def _handle_workflow(
        self, method: str, params: dict, workflow: Workflow | None
    ) -> dict:
        """Handle one workflow method locally; raise BadRequest on bad input."""
        log = self._get_event_log()
        if method == "event_log":
            kind = params.get("kind")
            session = params.get("session")
            if not isinstance(kind, str) or (
                session is not None and not isinstance(session, str)
            ):
                raise BadRequest("invalid event")
            return log.append(kind, session=session, payload=params.get("payload"))

        if method == "replay":
            after = params.get("after_seq", 0)
            session = params.get("session")
            if (
                isinstance(after, bool)
                or not isinstance(after, int)
                or after < 0
                or (session is not None and not isinstance(session, str))
            ):
                raise BadRequest("invalid replay")
            return {"events": log.replay(session=session, after_seq=after)}

        if workflow is None:
            raise BadRequest("workflow unavailable")

        if method == "plan":
            prompt = params.get("prompt")
            if not isinstance(prompt, str):
                raise BadRequest("invalid prompt")
            return {"plan": await workflow.plan(prompt)}

        if method == "grill":
            plan_text = params.get("plan_text")
            if not isinstance(plan_text, str):
                raise BadRequest("invalid plan")
            return {"grill": await workflow.grill(plan_text)}

        if method == "goal":
            title = params.get("title")
            if not isinstance(title, str):
                raise BadRequest("invalid title")
            return await workflow.goal(title)

        raise BadRequest("unknown workflow method")

    async def _handle_agent(self, method: str, params: dict, workflow: Workflow | None) -> dict:
        """Handle a task 5 local method; raise BadRequest on invalid input."""
        if workflow is None:
            raise BadRequest("workflow unavailable")

        if method == "request_approval":
            action = params.get("action")
            detail = params.get("detail")
            if not isinstance(action, str) or not isinstance(detail, str):
                raise BadRequest("invalid approval")
            approval_id = workflow.request_approval(action, detail)
            return {"approval_id": approval_id, "status": "pending"}

        if method == "approve":
            approval_id = params.get("approval_id")
            decision = params.get("decision")
            if not isinstance(approval_id, str) or not isinstance(decision, str):
                raise BadRequest("invalid decision")
            try:
                return await workflow.approve(approval_id, decision)
            except ValueError:
                raise BadRequest("invalid decision") from None

        if method == "background":
            session = params.get("session")
            prompt = params.get("prompt")
            if not isinstance(session, str) or not isinstance(prompt, str):
                raise BadRequest("invalid agent")
            agent_id = await workflow.background(session, prompt)
            return {"agent_id": agent_id, "status": "running"}

        if method == "cancel_agent":
            agent_id = params.get("agent_id")
            if not isinstance(agent_id, str):
                raise BadRequest("invalid agent")
            return {"cancelled": await workflow.cancel_agent(agent_id)}

        if method == "remember":
            session = params.get("session")
            text = params.get("text")
            if not isinstance(session, str) or not isinstance(text, str):
                raise BadRequest("invalid memory")
            await workflow.remember(session, text)
            return {"ok": True}

        if method == "recall":
            session = params.get("session")
            if not isinstance(session, str):
                raise BadRequest("invalid memory")
            return {"text": await workflow.recall(session)}

        if method == "worktree":
            name = params.get("name")
            if not isinstance(name, str):
                raise BadRequest("invalid worktree")
            try:
                path = workflow.worktree(name)
            except (ValueError, OSError, subprocess.SubprocessError):
                raise BadRequest("invalid worktree") from None
            return {"path": str(path)}

        raise BadRequest("unknown agent method")

    # -- local methods -------------------------------------------------------

    async def _handle_device(self, method: str, params: dict) -> dict:
        """Answer the local device methods without a subprocess.

        No token, OTP, command result, path from a rejection or other secret
        value is ever returned: status is booleans, approvals are the workflow's
        redacted descriptions and workspace errors are fixed objects. An
        approval is decided only by its exact, pending id.
        """
        from .device.auth import DeviceAuth
        from .device.lock import DeviceDaemonLock
        from .device.tools import (
            APPROVAL_MODES,
            DEFAULT_APPROVAL_MODE,
            ToolError,
            add_workspace_root,
            configured_workspace_roots,
            remove_workspace_root,
        )
        from .devices import DEFAULT_DEVICE_STATE_PATH

        # Approval posture is pure local config I/O. Like the workspace roots
        # it works even without a workflow; a missing device instance reports
        # the fail-closed default. Only an exact, valid value can set it.
        if method == "device.mode":
            requested = params.get("mode")
            tools = self._device_tools
            getter = getattr(tools, "approval_mode", None)
            if callable(getter):
                try:
                    mode = str(getter())
                except Exception:  # noqa: BLE001 - config error never reaches a frame
                    mode = DEFAULT_APPROVAL_MODE
            else:
                mode = DEFAULT_APPROVAL_MODE
            if requested is not None:
                # Validate here as well as in DeviceTools: a TUI frame must
                # never be able to widen the mode set (e.g. "Auto", a mapping
                # or a bool) by relying on a custom/injected tools object.
                if not isinstance(requested, str) or requested not in APPROVAL_MODES:
                    raise WorkspaceError("invalid_approval_mode")
                setter = getattr(tools, "set_approval_mode", None)
                if not callable(setter):
                    raise WorkspaceError("invalid_approval_mode")
                try:
                    applied = str(setter(requested))
                except ToolError as exc:
                    raise WorkspaceError(exc.code) from None
                except Exception:
                    raise WorkspaceError("invalid_approval_mode") from None
                if applied not in APPROVAL_MODES:
                    raise WorkspaceError("invalid_approval_mode")
                mode = applied
            # "auto" is a valid explicit opt-in (all three are); anything else
            # falls back to the fail-closed default.
            return {
                "mode": mode if mode in APPROVAL_MODES else DEFAULT_APPROVAL_MODE
            }

        # Workspace roots are pure local config I/O: no subprocess, no workflow
        # and no credential access. Every rejected value maps to a fixed error.
        if method in {
            "device.workspaces",
            "device.workspaces.add",
            "device.workspaces.remove",
        }:
            if method == "device.workspaces":
                return {"roots": configured_workspace_roots()}
            try:
                if method == "device.workspaces.add":
                    roots = add_workspace_root(
                        params.get("path"), force=params.get("force") is True
                    )
                else:
                    roots = remove_workspace_root(params.get("path"))
            except ToolError as exc:
                raise WorkspaceError(exc.code) from None
            # Persistence succeeded: make the embedded daemon's live allowlist
            # match the config right now (its own dispatch also reloads).
            if self._device_tools is not None:
                reload = getattr(self._device_tools, "reload_roots", None)
                if callable(reload):
                    reload()
            return {"roots": roots}

        if method == "device_status":
            auth = DeviceAuth(DEFAULT_DEVICE_STATE_PATH).status()
            return {
                "enrolled": bool(auth.get("enrolled")),
                "online": DeviceDaemonLock.running(),
                "local_register": bool(
                    self._device_manager_status().get("registered")
                ),
            }

        workflow = self._workflow_or_none()
        if workflow is None:
            raise BadRequest("device workflow unavailable")

        if method == "device_approvals":
            return {"approvals": workflow.pending_approvals()}

        if method == "device_approve":
            approval_id = params.get("approval_id")
            decision = params.get("decision", params.get("approve"))
            if not isinstance(approval_id, str) or not _SAFE_APPROVAL_ID.match(approval_id):
                raise BadRequest("invalid approval id")
            if not isinstance(decision, str) or decision.strip().lower() not in _APPROVAL_DECISIONS:
                raise BadRequest("invalid approval decision")
            pending = {row["approval_id"] for row in workflow.pending_approvals()}
            if approval_id not in pending:
                raise UnknownDeviceApproval("unknown approval")
            result = await workflow.approve(approval_id, decision.strip())
            return {
                "approval_id": approval_id,
                "action": str(result.get("action", "")),
                "status": str(result.get("status", "")),
            }

        raise BadRequest("unknown device method")

    @staticmethod
    def _device_manager_status() -> dict:
        from .devices import DEFAULT_DEVICE_STATE_PATH, DeviceManager

        return DeviceManager(DEFAULT_DEVICE_STATE_PATH).status()

    async def _initialize(self) -> dict:
        engine = self._engine
        if engine is None:
            return {
                "engine": None,
                "capabilities": [],
                "health": {"status": "unavailable"},
                "methods": list(METHODS),
            }
        health = await engine.health()
        # Health.detail is deliberately omitted: the zero-secret rule is
        # absolute, regardless of the Engine contract's "no secrets" promise.
        return {
            "engine": getattr(engine, "name", None),
            "capabilities": sorted(engine.capabilities()),
            "health": {"status": health.status},
            "methods": list(METHODS),
        }

    async def _history_messages(
        self, session_id: str | None, limit: Any
    ) -> list:
        """Best-effort history read; failures degrade to an empty chat."""
        call: dict[str, Any] = {}
        # The real `muse-cli history` flag is --thread; --session_id is not
        # accepted and silently yields an empty list, which hid replies in side
        # chats from the TUI's history polling.
        # An explicitly empty id means "main chat" and must not silently pick
        # up a previously open side chat. Only a non-empty string becomes a
        # --thread flag; bound it so a hostile id cannot bloat the child argv.
        if isinstance(session_id, str):
            selected = session_id
        else:
            selected = getattr(self, "_open_session_id", None)
        if isinstance(selected, str) and selected.strip():
            call["thread"] = selected.strip()[:500]
        if isinstance(limit, int) and not isinstance(limit, bool) and 0 < limit <= 500:
            call["limit"] = limit
        try:
            result = await self._runner.run("history", _args_from(call))
        except Exception:
            return []
        if not isinstance(result, dict):
            return []
        for key in ("messages", "chat_events"):
            value = result.get(key)
            if isinstance(value, list):
                return value
        return []

    async def _handle_bootstrap(self, method: str, params: dict) -> dict:
        """Answer a first-boot upstream method locally; never spawn a child.

        These four names exist in the upstream protocol but have no matching
        ``muse-cli`` subcommand. Every returned value comes from local,
        secret-free state: engine health, the engine's session listing, or
        credential *metadata*. Health ``detail``, credential values, paths and
        exception text are never returned.
        """
        if method == "connect":
            # Upstream shape consumed by Controller.boot(): vm_id, chat and
            # identity. No cookie, token, health detail or exception text is
            # ever placed in any of the three fields.
            engine = self._engine
            vm_id = ""
            transport = getattr(engine, "_transport", None) if engine is not None else None
            candidates = [getattr(transport, "vm_id", None)]
            if engine is not None:
                candidates.append(getattr(engine, "vm_id", None))
            # A freshly built transport has no live vm id yet, but the engine
            # may already know one from env or its 0600 cache (id only, never
            # a token). Fail soft: a missing/broken cache leaves vm_id empty.
            known = getattr(transport, "_known_vm_id", None)
            if callable(known):
                try:
                    candidates.append(known())
                except Exception:  # noqa: BLE001 - local metadata only
                    pass
            for candidate in candidates:
                if isinstance(candidate, str) and candidate.strip():
                    vm_id = candidate.strip()
                    break
            name = getattr(engine, "name", None) if engine is not None else None
            return {
                "vm_id": vm_id,
                "chat": {"session_id": self._open_session_id, "title": "main chat"},
                "identity": {"name": name} if isinstance(name, str) and name else None,
            }

        if method == "sessions":
            engine = self._engine
            sessions_fn = getattr(engine, "sessions", None) if engine is not None else None
            if not callable(sessions_fn):
                return {"sessions": []}
            try:
                sessions = await sessions_fn()
            except Exception:
                return {"sessions": []}
            return {"sessions": sessions if isinstance(sessions, list) else []}

        if method == "open":
            session_id = params.get("session_id")
            if session_id is not None and not isinstance(session_id, str):
                raise BadRequest("invalid session")
            title = params.get("title")
            if not isinstance(title, str) or not title:
                title = "main chat"
            # The state change itself is local and never spawns; only the
            # optional history read may use the runner, and it fails soft.
            if self._open_session_id != session_id:
                # Seq floors are per thread: do not carry a side chat's seq
                # into a different chat's fresh transcript.
                self._last_emitted_seq = 0
            self._open_session_id = session_id
            messages = await self._history_messages(session_id, params.get("limit"))
            return {
                "chat": {"session_id": session_id, "title": title},
                "messages": messages,
            }

        if method == "login":
            # Discovery inspects metadata only: presence and permission mode.
            # Never launch an interactive login and never read a value.
            try:
                from .auth import discover_credentials

                found = discover_credentials()
            except Exception:
                found = {}
            sources = {
                name: {
                    "present": bool(getattr(cred, "present", False)),
                    "mode_ok": bool(getattr(cred, "mode_ok", False)),
                }
                for name, cred in sorted(found.items())
            }
            noise = sources.get("noise")
            if noise is not None:
                authenticated = noise["present"] and noise["mode_ok"]
            else:
                authenticated = any(
                    state["present"] and state["mode_ok"] for state in sources.values()
                )
            return {
                "ok": authenticated,
                "authenticated": authenticated,
                "sources": sources,
            }

        raise BadRequest("unknown bootstrap method")

    @staticmethod
    async def _collect_chat(
        engine: Engine,
        request: ChatRequest,
        on_chunk: Any = None,
    ) -> tuple[list[str], list[str], int]:
        """Consume an engine chat stream into text, deltas and the gateway seq.

        ``on_chunk`` receives each chunk as it arrives so the bridge can push a
        live preview and activity rows instead of only the finished message.
        """
        parts: list[str] = []
        deltas: list[str] = []
        finals: list[str] = []
        seq = 0
        async for chunk in engine.chat(request):
            if on_chunk is not None:
                on_chunk(chunk)
            if chunk.kind not in {"text_delta", "final"}:
                continue
            if chunk.text:
                if chunk.kind == "final":
                    finals.append(chunk.text)
                else:
                    parts.append(chunk.text)
                    deltas.append(chunk.text)
            data = chunk.data if isinstance(chunk.data, dict) else {}
            candidate = data.get("seq")
            if isinstance(candidate, int) and not isinstance(candidate, bool):
                seq = candidate
        # A streamed reply sends the same words as deltas and as final. Return
        # only the finals so the displayed message is never written twice.
        return (finals or parts), deltas, seq

    async def _handle_send(self, params: dict) -> dict:
        """Drive the configured engine's chat stream locally (no subprocess).

        Upstream chat events (message/draft/thinking/idle) are pushed on the
        protocol channel; the response is the declared ``{sent, baseline}``.
        The ``open`` selection is forwarded as ``ChatRequest.session_id``.
        """
        engine = self._engine
        if engine is None:  # guarded by handle(); documented CLI fallback there
            raise DelegationError("engine unavailable")
        text = params.get("text")
        if not isinstance(text, str) or not text.strip():
            raise BadRequest("invalid text")
        # An oversized prompt would become one unbounded chat message (and an
        # unbounded pushed event); reject it with the fixed bad-request error.
        if len(text.encode("utf-8")) > MAX_PAYLOAD_BYTES:
            raise BadRequest("invalid text")
        # Attachments are local path *references*, never file contents. Keep
        # only short strings, cap the list and never log or echo a value.
        raw_attachments = params.get("attachments")
        attachments: tuple[str, ...] = ()
        if isinstance(raw_attachments, list):
            cleaned = [
                item.strip()[:500]
                for item in raw_attachments
                if isinstance(item, str) and item.strip()
            ][:20]
            attachments = tuple(cleaned)
        # TS is the single source for the local-attachment annotation; do not
        # append it here or the user message renders it twice.
        request = ChatRequest(
            messages=[{"role": "user", "content": text}],
            stream=True,
            engine=getattr(engine, "name", None),
            session_id=self._open_session_id,
            attachments=attachments,
        )
        session_id = self._open_session_id
        # The TUI merges messages by seq and sorts ascending. A bridge-local
        # 1/2 would place these two new rows above hundreds of historical ones,
        # so the reply never appears on screen. Seed from live history instead.
        floor = 0
        try:
            recent = await self._history_messages(session_id, 1)
            for item in recent:
                if not isinstance(item, dict):
                    continue
                candidate = item.get("seq")
                if isinstance(candidate, int) and not isinstance(candidate, bool):
                    floor = max(floor, candidate)
        except Exception:  # noqa: BLE001 - a failed read keeps the local floor
            pass
        # A failed/stale history read must never reuse a seq we already pushed.
        floor = max(floor, self._last_emitted_seq)
        user_seq = max(floor + 1, self._next_seq())
        self._last_emitted_seq = user_seq
        reply_seq = user_seq + 1
        at_ms = int(time.time() * 1000)
        self._push(
            "message",
            {
                "session_id": session_id,
                "message": {
                    "seq": user_seq,
                    "id": f"user-{user_seq}",
                    "role": "user",
                    "text": text,
                    "at_ms": at_ms,
                    "final": True,
                    "push": False,
                    "files": [],
                },
            },
        )
        self._push("thinking", {"session_id": session_id, "since_ms": at_ms})

        live_draft = {"n": 0, "text": ""}

        def on_chunk(chunk: Any) -> None:
            """Push streamed preview text and real activity rows immediately."""
            kind = getattr(chunk, "kind", "")
            text = getattr(chunk, "text", "")
            data = chunk.data if isinstance(getattr(chunk, "data", None), dict) else {}
            if kind == "text_delta" and isinstance(text, str) and text:
                live_draft["n"] += 1
                live_draft["text"] += text
                self._push(
                    "draft",
                    {
                        "session_id": session_id,
                        "message": {
                            "seq": reply_seq,
                            "id": f"assistant-{reply_seq}-draft",
                            "role": "assistant",
                            "text": live_draft["text"][:MAX_PAYLOAD_BYTES],
                            "at_ms": at_ms + 1,
                            "final": False,
                            "push": False,
                            "files": [],
                        },
                    },
                )
            elif kind == "activity" and data:
                # Fixed-shape, content-free metadata: type/title/status only.
                self._push(
                    "activity",
                    {
                        "session_id": session_id,
                        "activity": {
                            key: str(data.get(key, ""))[:300]
                            for key in ("type", "title", "status_title", "status", "at_ms")
                        },
                    },
                )

        try:
            # The stream runs on the same loop as every other request; without
            # a deadline a silent engine would wedge ping/shutdown as well.
            parts, deltas, seq = await asyncio.wait_for(
                self._collect_chat(engine, request, on_chunk=on_chunk),
                timeout=self._chat_timeout,
            )
        except Exception:
            self._push("idle", {"session_id": session_id, "replied": False})
            raise
        reply = "".join(parts)
        if not reply:
            self._push("idle", {"session_id": session_id, "replied": False})
            raise DelegationError("empty reply")
        # Prefer the server's real seq only when it is strictly newer than the
        # user row we just pushed. A stale/small server seq (common when the
        # gateway counts from 1 in a fresh chat) used to overwrite the user's
        # seq, so the TUI merged the assistant row on top of it.
        if seq > user_seq:
            reply_seq = seq
        self._last_emitted_seq = max(self._last_emitted_seq, reply_seq)
        # With a real streamed preview the live drafts already showed the text;
        # a scripted/offline engine still gets the single synthetic draft.
        acc = ""
        for piece in ([] if live_draft["n"] else deltas) or [reply]:
            acc += piece
            self._push(
                "draft",
                {
                    "session_id": session_id,
                    "message": {
                        "seq": reply_seq,
                        "id": f"assistant-{reply_seq}",
                        "role": "assistant",
                        "text": acc,
                        "at_ms": at_ms + 1,
                        "final": False,
                        "push": False,
                        "files": [],
                    },
                },
            )
        self._push(
            "message",
            {
                "session_id": session_id,
                "message": {
                    "seq": reply_seq,
                    "id": f"assistant-{reply_seq}",
                    "role": "assistant",
                    "text": reply,
                    "at_ms": at_ms + 1,
                    "final": True,
                    "push": False,
                    "files": [],
                },
            },
        )
        self._push("idle", {"session_id": session_id, "replied": True})
        return {"sent": True, "baseline": floor}

    # -- raw gateway escape hatch --------------------------------------------

    async def raw(
        self, method: str, body: dict, params: dict, timeout: float
    ) -> dict:
        """Call any allowlisted gateway method via ``muse-cli raw``.

        ``method`` must be present in the vendored route table; otherwise a
        ``BadRequest`` is raised and a secret-free ``raw.rejected`` audit entry
        is appended. The target method, body and params are passed as explicit
        argv items (never through a shell).
        """
        if (
            not isinstance(method, str)
            or not _SAFE_GATEWAY_METHOD.match(method)
            or method not in self._gateway_methods
        ):
            self.events.append((RAW_REJECTED_EVENT, {}))
            raise BadRequest("unknown gateway method")

        # bool is an int subclass; nan/inf must not reach the CLI either.
        if (
            isinstance(timeout, bool)
            or not isinstance(timeout, (int, float))
            or not math.isfinite(timeout)
            or timeout <= 0
        ):
            self.events.append((RAW_REJECTED_EVENT, {}))
            raise InvalidRawTimeout("invalid raw timeout")

        safe_body = body if isinstance(body, dict) else {}
        args: list[str] = [
            method,
            "--body",
            json.dumps(safe_body, ensure_ascii=False),
        ]
        if isinstance(params, dict):
            for key, value in params.items():
                if not isinstance(key, str) or not _SAFE_FLAG.match(key):
                    # Dropping an unsafe key must leave an audit trace; the
                    # payload stays empty so no request data is ever logged.
                    self.events.append((RAW_REJECTED_EVENT, {}))
                    continue
                args.extend(["--param", f"{key}={value}"])
        args.extend(["--timeout", str(timeout)])
        # Bound the whole argv before spawning. A large body/params object
        # would otherwise blow ARG_MAX or let a hostile frame exhaust memory.
        if sum(len(item.encode("utf-8")) for item in args) > MAX_RAW_PAYLOAD_BYTES:
            self.events.append((RAW_REJECTED_EVENT, {}))
            raise PayloadTooLarge("raw payload too large")
        return await self._runner.run("raw", args, timeout=timeout)

    # -- request handling ----------------------------------------------------

    async def handle(self, frame: dict) -> dict:
        """Answer one decoded request frame. Never raises on bad input."""
        if not isinstance(frame, dict):
            return {"id": None, "error": dict(BAD_REQUEST)}

        rid = frame.get("id")
        method = frame.get("method")
        # Upstream treats a falsy params as {} but rejects a truthy non-object.
        params = frame.get("params") or {}

        if not isinstance(method, str) or not isinstance(params, dict):
            return {"id": rid, "error": dict(BAD_REQUEST)}

        if method == "initialize":
            return {"id": rid, "result": await self._initialize()}
        if method == "ping":
            return {"id": rid, "result": {"pong": True}}
        if method == "shutdown":
            self._shutdown = True
            return {"id": rid, "result": {}}

        # Task 4: workflow names are answered by hidden local handlers. No
        # subprocess is spawned and no engine error text ever reaches a frame.
        if method in WORKFLOW_LOCAL:
            workflow = self._workflow_or_none()
            # Without an engine, ``goal`` keeps the legacy CLI behaviour.
            if workflow is not None or method in {"event_log", "replay"}:
                try:
                    result = await self._handle_workflow(method, params, workflow)
                except PayloadTooLarge:
                    # Fixed, content-free error; never echo the payload back.
                    self.events.append(("event.rejected", {}))
                    return {"id": rid, "error": dict(EVENT_TOO_LARGE)}
                except BadRequest:
                    self.events.append(("method.rejected", {}))
                    return {"id": rid, "error": dict(BAD_REQUEST)}
                except Exception:
                    # Deliberately discard the exception: its text may contain
                    # credentials from the engine or the event payload.
                    return {"id": rid, "error": dict(WORKFLOW_UNAVAILABLE)}
                if not isinstance(result, dict):
                    return {"id": rid, "error": dict(WORKFLOW_UNAVAILABLE)}
                return {"id": rid, "result": _sanitize(result)}

        # Device methods are hidden local handlers: the TUI's approvals panel
        # and status bar use them, and they never reach CLI delegation.
        if method in DEVICE_LOCAL:
            try:
                result = await self._handle_device(method, params)
            except WorkspaceError as exc:
                error = _WORKSPACE_ERRORS.get(exc.code, WORKSPACE_INVALID)
                return {"id": rid, "error": dict(error)}
            except UnknownDeviceApproval:
                return {"id": rid, "error": dict(DEVICE_UNKNOWN_APPROVAL)}
            except BadRequest:
                return {"id": rid, "error": dict(DEVICE_INVALID)}
            except Exception:
                # Discard exception text: it may carry a path or token value.
                return {"id": rid, "error": dict(DEVICE_UNAVAILABLE)}
            return {"id": rid, "result": _sanitize(result)}

        # Task 5: approvals, agents, worktrees and memory are also local. No
        # subprocess is spawned and no exception text reaches the frame.
        if method in AGENT_LOCAL:
            workflow = self._workflow_or_none()
            try:
                result = await self._handle_agent(method, params, workflow)
            except PayloadTooLarge:
                self.events.append(("event.rejected", {}))
                return {"id": rid, "error": dict(EVENT_TOO_LARGE)}
            except BadRequest:
                self.events.append(("method.rejected", {}))
                return {"id": rid, "error": dict(BAD_REQUEST)}
            except Exception:
                return {"id": rid, "error": dict(WORKFLOW_UNAVAILABLE)}
            if not isinstance(result, dict):
                return {"id": rid, "error": dict(WORKFLOW_UNAVAILABLE)}
            return {"id": rid, "result": _sanitize(result)}

        # Engine-backed chat is local. ``muse-cli send`` is a *different*
        # process with its own client; delegating here would bypass our
        # NoiseEngine (and therefore auto-wake) entirely. DELEGABLE still lists
        # ``send`` for the no-engine fallback below.
        if method == "send" and self._engine is not None:
            try:
                result = await self._handle_send(params)
            except BadRequest:
                self.events.append(("method.rejected", {}))
                return {"id": rid, "error": dict(BAD_REQUEST)}
            except Exception:
                # Fixed, content-free error: engine text may carry secret data.
                return {"id": rid, "error": dict(DELEGATION_FAILED)}
            return {"id": rid, "result": _sanitize(result)}

        # First-boot protocol names are local: no CLI command exists for them,
        # so they must reach a handler before the delegation/allowlist checks.
        if method in BOOTSTRAP_LOCAL:
            try:
                result = await self._handle_bootstrap(method, params)
            except BadRequest:
                self.events.append(("method.rejected", {}))
                return {"id": rid, "error": dict(BAD_REQUEST)}
            except Exception:
                # Fixed, content-free error: handler exception text may carry
                # credential or health detail.
                return {"id": rid, "error": dict(DELEGATION_FAILED)}
            return {"id": rid, "result": _sanitize(result)}

        # Approval gate (security boundary): every mutating action is checked
        # before delegation. With no workflow there is nobody who could grant
        # an approval, so the bridge fails closed instead of delegating.
        is_mutating = method in MUTATING_METHODS or (
            method == "raw" and _is_mutating_raw(params)
        )
        # ``session_op`` with op=delete is the same mutating session-delete
        # command, so it must not bypass the gate.
        if method == "session_op" and isinstance(params, dict) and params.get("op") == "delete":
            is_mutating = True
        if is_mutating:
            workflow = self._workflow_or_none()
            if workflow is None:
                self.events.append(("approval.unavailable", {}))
                return {"id": rid, "error": dict(APPROVAL_UNAVAILABLE)}

            fingerprint = _approval_fingerprint(method, params)
            action = f"bridge:{method}:{fingerprint[:12]}"
            approval_id = params.get("approval_id")
            if not isinstance(approval_id, str):
                new_id = workflow.request_approval(
                    action, f"method={method}", fingerprint=fingerprint
                )
                return {
                    "id": rid,
                    "result": {
                        "status": "pending",
                        "approval_id": new_id,
                        "action": action,
                    },
                }
            status = workflow.approval_status(approval_id, action)
            # Both bindings must hold: the signed action (which embeds the
            # digest prefix) and the full stored request fingerprint. Using
            # Workflow.approval_fingerprint here keeps the gate honest even if
            # an action string is ever rebuilt differently.
            if status == "approved" and workflow.approval_fingerprint(approval_id) == fingerprint:
                pass  # grant is valid for exactly this request; delegate below
            elif status in {"mismatch", "unknown", "approved"}:
                # The id belonged to another request (or does not exist). Bind
                # this request to a fresh id; never inherit the earlier grant.
                new_id = workflow.request_approval(
                    action, f"method={method}", fingerprint=fingerprint
                )
                return {
                    "id": rid,
                    "result": {
                        "status": "pending",
                        "approval_id": new_id,
                        "action": action,
                    },
                }
            else:
                # "pending" or "denied": report the bound id without re-issuing.
                return {
                    "id": rid,
                    "result": {
                        "status": status,
                        "approval_id": approval_id,
                        "action": action,
                    },
                }

        if method not in DELEGABLE or not _SAFE_COMMAND.match(method):
            self.events.append(("method.rejected", {}))
            return {"id": rid, "error": dict(UNKNOWN_METHOD)}

        try:
            if method == "raw":
                result = await self.raw(
                    params.get("method"),
                    params.get("body") or {},
                    params.get("params") or {},
                    params.get("timeout", DEFAULT_RUN_TIMEOUT),
                )
            else:
                command = COMMANDS.get(method, method)
                # ``approval_id`` is gate control metadata, never a CLI flag.
                call_params = {k: v for k, v in params.items() if k != "approval_id"}
                if method == "session_op":
                    op = params.get("op")
                    if not isinstance(op, str) or op not in SESSION_OPS:
                        self.events.append(("method.rejected", {}))
                        return {"id": rid, "error": dict(UNKNOWN_METHOD)}
                    # ``op`` selects the command; it is not a CLI flag.
                    command = f"session-{op}"
                    # Drop ``op`` from the already-filtered params: rebuilding
                    # from the raw request would reintroduce ``approval_id`` as
                    # a CLI flag on the approved retry.
                    call_params = {k: v for k, v in call_params.items() if k != "op"}
                result = await self._runner.run(command, _args_from(call_params))
        except PayloadTooLarge:
            # Fixed, content-free error; raw() already appended the audit event.
            self.events.append(("event.rejected", {}))
            return {"id": rid, "error": dict(EVENT_TOO_LARGE)}
        except InvalidRawTimeout:
            # Fixed, content-free error; raw() already appended the audit event.
            return {"id": rid, "error": dict(BAD_REQUEST)}
        except BadRequest:
            # raw() raised only for an unknown gateway method (fixed error).
            return {"id": rid, "error": dict(UNKNOWN_METHOD)}
        except Exception:
            # Deliberately discard the exception: its text may contain secrets.
            return {"id": rid, "error": dict(DELEGATION_FAILED)}

        if not isinstance(result, dict):
            return {"id": rid, "error": dict(DELEGATION_FAILED)}
        if result.get("stderr") or result.get("error") or result.get("ok") is False:
            # A runner signals failure through ``stderr`` (or an error flag).
            # Its value is never copied into the frame.
            return {"id": rid, "error": dict(DELEGATION_FAILED)}

        return {"id": rid, "result": _sanitize(result)}

    # -- lifecycle -----------------------------------------------------------

    async def close(self) -> None:
        """Reap background agents, then close the engine. Idempotent."""
        if self._closed:
            return
        self._closed = True

        task = self._local_trace_task
        if task is not None:
            task.cancel()
            with suppress(asyncio.CancelledError, Exception):
                await task
            self._local_trace_task = None

        # Cancel and await every registered agent task so no orphan survives
        # a bridge shutdown, then empty the registry.
        workflow = self._workflow
        if workflow is not None:
            agents = getattr(workflow, "_agents", None)
            if isinstance(agents, dict):
                for agent_id in list(agents):
                    with suppress(asyncio.CancelledError, Exception):
                        await workflow.cancel_agent(agent_id)
                agents.clear()

        engine = self._engine
        if engine is not None:
            await engine.close()

    @staticmethod
    def _emit(obj: dict) -> None:
        """Write one protocol line; responses and events share this channel."""
        sys.stdout.write(
            json.dumps(obj, ensure_ascii=False, separators=(",", ":"), default=str) + "\n"
        )
        sys.stdout.flush()

    async def run(self) -> None:
        """Serve JSON lines on stdin/stdout until EOF or a ``shutdown`` frame."""
        try:
            # Upstream emits this before serving; the vendored TUI waits for it.
            self._emit_safe(
                {"event": "ready", "data": {"version": BRIDGE_VERSION, "demo": DEMO}}
            )
            while not self._shutdown:
                line = await asyncio.to_thread(sys.stdin.readline)
                if not line:
                    break
                line = line.strip()
                if not line:
                    continue
                try:
                    frame = json.loads(line)
                except ValueError:
                    response: dict = {"id": None, "error": dict(BAD_REQUEST)}
                else:
                    response = (
                        await self.handle(frame)
                        if isinstance(frame, dict)
                        else {"id": None, "error": dict(BAD_REQUEST)}
                    )
                self._emit_safe(response)
                if self._shutdown:
                    break
        finally:
            await self.close()


__all__ = [
    "UPSTREAM_METHODS",
    "EXTRA_METHODS",
    "AGENT_METHODS",
    "METHODS",
    "COMMANDS",
    "DEVICE_METHODS",
    "DEVICE_LOCAL",
    "BOOTSTRAP_LOCAL",
    "ARRAY_WRAPPERS",
    "LOCAL_METHODS",
    "WORKFLOW_LOCAL",
    "AGENT_LOCAL",
    "MUTATING_METHODS",
    "DELEGABLE",
    "DEFAULT_RUN_TIMEOUT",
    "DEFAULT_CHAT_TIMEOUT",
    "MAX_RAW_PAYLOAD_BYTES",
    "BRIDGE_VERSION",
    "DEMO",
    "BAD_REQUEST",
    "UNKNOWN_METHOD",
    "DELEGATION_FAILED",
    "RAW_REJECTED_EVENT",
    "SESSION_OPS",
    "GATEWAY_METHODS",
    "WORKFLOW_METHODS",
    "WORKFLOW_UNAVAILABLE",
    "APPROVAL_UNAVAILABLE",
    "APPROVAL_MODE_INVALID",
    "GATEWAY_HTTP_METHODS",
    "EVENT_TOO_LARGE",
    "BadRequest",
    "InvalidRawTimeout",
    "DelegationError",
    "CliRunner",
    "TuiBridge",
]
