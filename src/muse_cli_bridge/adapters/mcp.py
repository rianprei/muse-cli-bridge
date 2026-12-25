"""MCP stdio adapter: a JSON-RPC tool dispatcher over the bridge engines.

The adapter is a pure in-process dispatcher: :meth:`MCPServer.handle` consumes
one decoded JSON-RPC frame and returns the response frame.  The stdio loop
itself lives in the CLI (Task 10), which reads newline-delimited JSON from
stdin and writes the returned frame back.

The public tool surface comes from :mod:`muse_cli_bridge.tools`: the
:class:`~muse_cli_bridge.tools.ToolRegistry` built at construction is the single
source for ``tools/list`` metadata and for dispatch. The six workflow tools
(``muse_plan``, ``muse_grill``, ``muse_goal``, ``muse_replay``, ``muse_approve``,
``muse_raw``) use injected collaborators:

* workflow tools call an injected ``Workflow`` (or a duck-typed equivalent);
* ``muse_replay`` reads an injected ``EventLog``;
* ``muse_raw`` calls ``TuiBridge.handle({"method": "raw", ...})`` so the
  bridge's own request-bound approval gate is the *only* path to the gateway --
  there is no separate or bypassable raw implementation here.

Forward interfaces are consumed **structurally** and type checked against
local Protocols. No secret value is ever produced here: ``muse_doctor`` reports
only engine names, statuses and credential booleans, upstream exception text is
never echoed, and raw error text is replaced by a fixed message.
"""

from __future__ import annotations

import json
import uuid
from collections.abc import AsyncIterator
from typing import Any, Protocol

from ..auth import discover_credentials
from ..errors import BridgeError
from ..models import ChatRequest, Chunk, Engine
from ..sanitize import sanitize
from ..tools import TOOL_NAMES, Hooks, build_tool_registry
from ..workflow import DEFAULT_EVENT_LOG_PATH, EventLog

PROTOCOL_VERSION = "2025-06-18"
SERVER_NAME = "muse-cli-bridge"
SERVER_VERSION = "0.1.0"

# JSON-RPC error codes we use (the standard range plus MCP's tool errors as
# successful tool results with ``isError``).
_INVALID_REQUEST = -32600
_INVALID_PARAMS = -32602
_METHOD_NOT_FOUND = -32601

# Fixed, content-free messages for tool errors. Never interpolate arguments,
# exception text or upstream responses into these.
WORKFLOW_UNAVAILABLE = "workflow unavailable"
WORKFLOW_FAILED = "workflow request failed"
BRIDGE_UNAVAILABLE = "bridge unavailable"
RAW_FAILED = "raw request failed"
DEFAULT_RAW_TIMEOUT = 30.0


class Router(Protocol):
    """Structural type for the router supplied by Task 9 (never imported)."""

    async def stream(self, req: ChatRequest) -> AsyncIterator[Chunk]: ...

    def explain(self, req: ChatRequest) -> str: ...


class Bridge(Protocol):
    """Structural type for the TuiBridge approval gate (never imported)."""

    async def handle(self, frame: dict) -> dict: ...


class WorkflowLike(Protocol):
    """Structural type for the injected workflow engine."""

    async def plan(self, prompt: str) -> str: ...

    async def grill(self, plan_text: str) -> str: ...

    async def goal(self, title: str) -> dict: ...

    async def approve(self, approval_id: str, decision: str) -> dict: ...


class _InvalidParams(Exception):
    """Client sent a malformed tool argument; already a safe, static message."""


class _FixedError(Exception):
    """A fixed, content-free tool error safe to return as ``isError`` text."""

    def __init__(self, message: str) -> None:
        super().__init__(message)
        self.message = message


def _ok(request_id: Any, result: dict[str, Any]) -> dict[str, Any]:
    return {"jsonrpc": "2.0", "id": request_id, "result": result}


def _error(request_id: Any, code: int, message: str) -> dict[str, Any]:
    return {"jsonrpc": "2.0", "id": request_id, "error": {"code": code, "message": message}}


def _text_response(text: str, *, is_error: bool = False) -> dict[str, Any]:
    result: dict[str, Any] = {"content": [{"type": "text", "text": text}]}
    if is_error:
        result["isError"] = True
    return result


def _safe_message(exc: BridgeError) -> str:
    """Fixed message keyed by status; never echo upstream ``str(exc)``."""
    if exc.status_code in (401, 503):
        return "engine unavailable: authentication required"
    if exc.status_code == 502:
        return "all engines failed"
    return "internal error"


def _json(value: Any) -> str:
    return json.dumps(value, ensure_ascii=False, default=str)


def _as_text(value: Any) -> str:
    return value if isinstance(value, str) else _json(value)


class MCPServer:
    """Dispatch MCP JSON-RPC frames through a registry of typed tools."""

    def __init__(
        self,
        router: Router,
        engines: dict[str, Engine],
        *,
        bridge: Bridge | None = None,
        workflow: WorkflowLike | None = None,
        event_log: EventLog | None = None,
        hooks: Hooks | None = None,
    ) -> None:
        self.router = router
        self.engines = engines
        self._bridge = bridge
        self._workflow = workflow
        self._event_log = event_log
        self._hooks = hooks
        self._session_id: str | None = None
        # The registry is the single source for the 16 tools. Handlers are bound
        # to ``_dispatch`` so metadata and dispatch can never drift apart.
        self.registry = build_tool_registry(self._dispatch, hooks=hooks)

    # -- JSON-RPC surface -----------------------------------------------------

    async def handle(self, frame: Any) -> dict[str, Any]:
        """Handle one decoded JSON-RPC frame and return the response frame."""
        if not isinstance(frame, dict):
            return _error(None, _INVALID_REQUEST, "Invalid Request")

        method = frame.get("method")
        request_id = frame.get("id")
        params = frame.get("params")
        if not isinstance(params, dict):
            params = {}
        if not isinstance(method, str):
            return _error(request_id, _INVALID_REQUEST, "Invalid Request")

        if method == "initialize":
            return _ok(
                request_id,
                {
                    "protocolVersion": PROTOCOL_VERSION,
                    "capabilities": {"tools": {"listChanged": False}},
                    "serverInfo": {"name": SERVER_NAME, "version": SERVER_VERSION},
                },
            )

        # Notifications (no id) are deliberately answerless. The CLI stdio loop
        # skips empty frames instead of writing a bogus JSON-RPC response.
        if method in ("notifications/initialized", "initialized"):
            return {}

        if method == "ping":
            return _ok(request_id, {})

        if method == "tools/list":
            return _ok(request_id, {"tools": [tool.to_mcp() for tool in self.registry.list()]})

        if method == "tools/call":
            name = params.get("name")
            if not isinstance(name, str) or name not in self.registry.names():
                return _error(request_id, _METHOD_NOT_FOUND, f"Unknown tool: {name}")
            arguments = params.get("arguments") or {}
            if not isinstance(arguments, dict):
                return _error(request_id, _INVALID_PARAMS, "arguments must be an object")
            try:
                text = await self.registry.call(name, arguments)
            except _InvalidParams as exc:
                return _error(request_id, _INVALID_PARAMS, str(exc))
            except _FixedError as exc:
                # The message is a module constant, never caller/upstream text.
                return _ok(request_id, _text_response(exc.message, is_error=True))
            except BridgeError as exc:
                return _ok(request_id, _text_response(_safe_message(exc), is_error=True))
            except Exception:  # noqa: BLE001 - never leak upstream details/secrets
                return _ok(request_id, _text_response("internal error", is_error=True))
            return _ok(request_id, _text_response(_as_text(text)))

        return _error(request_id, _METHOD_NOT_FOUND, f"Method not found: {method}")

    # -- tool dispatch --------------------------------------------------------

    def _get_event_log(self) -> EventLog:
        if self._event_log is None:
            self._event_log = EventLog(DEFAULT_EVENT_LOG_PATH)
        return self._event_log

    async def _workflow_call(self, method: str, *args: Any) -> Any:
        """Call an injected workflow method, mapping failures to fixed errors."""
        workflow = self._workflow
        call = getattr(workflow, method, None) if workflow is not None else None
        if not callable(call):
            raise _FixedError(WORKFLOW_UNAVAILABLE)
        try:
            return await call(*args)
        except _FixedError:
            raise
        except Exception:  # noqa: BLE001 - downstream text may carry secrets
            raise _FixedError(WORKFLOW_FAILED) from None

    async def _raw(self, args: dict[str, Any]) -> str:
        """Delegate to the bridge's ``raw`` method -- its approval gate applies."""
        bridge = self._bridge
        if bridge is None or not callable(getattr(bridge, "handle", None)):
            raise _FixedError(BRIDGE_UNAVAILABLE)

        params: dict[str, Any] = {
            "method": args.get("method"),
            "body": args.get("body") or {},
            "params": args.get("params") or {},
            "timeout": args.get("timeout", DEFAULT_RAW_TIMEOUT),
        }
        approval_id = args.get("approval_id")
        if isinstance(approval_id, str):
            params["approval_id"] = approval_id

        try:
            response = await bridge.handle({"id": 1, "method": "raw", "params": params})
        except Exception:  # noqa: BLE001
            raise _FixedError(RAW_FAILED) from None
        if not isinstance(response, dict) or "error" in response:
            # The bridge's error text is fixed, but we still never echo it: any
            # upstream detail must stay behind a single content-free message.
            raise _FixedError(RAW_FAILED)
        return _json(sanitize(response.get("result", response)))

    async def _dispatch(self, name: str, args: dict[str, Any]) -> str:
        if name == "muse_chat":
            return await self._chat(args)
        if name == "muse_status":
            return await self._status()
        if name == "muse_new_chat":
            return self._new_chat()
        if name == "muse_read_last":
            return await self._read_last()
        if name == "muse_goals":
            return _json(await self._noise_call("goals"))
        if name == "muse_ideas":
            return _json(await self._noise_call("ideas"))
        if name == "muse_feed":
            return _json(await self._noise_call("feed"))
        if name == "muse_generate_image":
            return await self._generate("generate_image", args)
        if name == "muse_generate_video":
            return await self._generate("generate_video", args)
        if name == "muse_doctor":
            return await self._doctor()

        # Task 6 workflow tools. Each argument is validated here; only fixed
        # messages leave the adapter on failure.
        if name == "muse_plan":
            prompt = args.get("prompt")
            if not isinstance(prompt, str):
                raise _InvalidParams("prompt must be a string")
            return _as_text(await self._workflow_call("plan", prompt))
        if name == "muse_grill":
            plan_text = args.get("plan_text")
            if not isinstance(plan_text, str):
                raise _InvalidParams("plan_text must be a string")
            return _as_text(await self._workflow_call("grill", plan_text))
        if name == "muse_goal":
            title = args.get("title")
            if not isinstance(title, str):
                raise _InvalidParams("title must be a string")
            return _as_text(await self._workflow_call("goal", title))
        if name == "muse_approve":
            approval_id = args.get("approval_id")
            decision = args.get("decision")
            if not isinstance(approval_id, str) or not isinstance(decision, str):
                raise _InvalidParams("approval_id and decision must be strings")
            return _as_text(await self._workflow_call("approve", approval_id, decision))
        if name == "muse_replay":
            after = args.get("after_seq", 0)
            session = args.get("session")
            if (
                isinstance(after, bool)
                or not isinstance(after, int)
                or after < 0
                or (session is not None and not isinstance(session, str))
            ):
                raise _InvalidParams("invalid replay parameters")
            return _json({"events": self._get_event_log().replay(session=session, after_seq=after)})
        if name == "muse_raw":
            return await self._raw(args)
        raise KeyError(name)  # unreachable: handle() validates against the registry

    # -- existing (Task 7) tool implementations -------------------------------

    async def _chat(self, args: dict[str, Any]) -> str:
        message = args.get("message", args.get("prompt", ""))
        if not isinstance(message, str) or not message:
            raise _InvalidParams("message must be a non-empty string")

        def optional_string(key: str) -> str | None:
            value = args.get(key)
            return value if isinstance(value, str) and value else None

        req = ChatRequest(
            messages=[{"role": "user", "content": message}],
            model=optional_string("model"),
            engine=optional_string("engine"),
            workspace=optional_string("workspace"),
            stream=True,
        )

        parts: list[str] = []
        final = ""
        async for chunk in self.router.stream(req):
            if not isinstance(chunk, Chunk):
                continue
            if chunk.kind == "text_delta":
                parts.append(chunk.text)
            elif chunk.kind == "final":
                final = chunk.text
            elif chunk.kind == "error":
                raise BridgeError("engine error")
        # Deltas are the authoritative incremental stream (the CLI also emits a
        # full-text final). Fall back to the final chunk when there were none.
        return "".join(parts) or final

    async def _status(self) -> str:
        lines: list[str] = []
        for name, engine in self.engines.items():
            try:
                status = (await engine.health()).status
            except Exception:  # noqa: BLE001 - report unhealthy, never leak details
                status = "unavailable"
            lines.append(f"{name}: {status}")
        return "\n".join(lines) or "no engines configured"

    async def _doctor(self) -> str:
        """Credential presence and permissions only -- no paths and no values."""
        lines = [await self._status()]
        try:
            credentials = discover_credentials()
        except Exception:  # noqa: BLE001 - doctor stays usable on filesystem errors
            credentials = {}
        for key in ("official", "noise", "cdp"):
            credential = credentials.get(key)
            if credential is None:
                lines.append(f"credential {key}: unknown")
            else:
                lines.append(
                    f"credential {key}: present={credential.present} "
                    f"mode_ok={credential.mode_ok}"
                )
        return "\n".join(lines)

    def _new_chat(self) -> str:
        self._session_id = uuid.uuid4().hex[:12]
        return f"new chat session: {self._session_id}"

    async def _noise_call(self, method: str) -> Any:
        engine = self.engines.get("noise")
        if engine is None:
            raise BridgeError("noise engine not configured")
        call = getattr(engine, method, None)
        if not callable(call):
            raise BridgeError(f"noise engine does not support {method}")
        return await call()

    async def _read_last(self) -> str:
        engine = self.engines.get("noise")
        if engine is None:
            raise BridgeError("noise engine not configured")
        reader = getattr(engine, "read_last", None)
        if callable(reader):
            value = await reader()
        else:
            sessions = await self._noise_call("sessions")
            value = sessions[0] if sessions else {}
        return _json(value)

    async def _generate(self, method: str, args: dict[str, Any]) -> str:
        prompt = args.get("prompt")
        if not isinstance(prompt, str) or not prompt:
            raise _InvalidParams("prompt must be a non-empty string")
        engine = self.engines.get("cdp")
        if engine is None:
            raise BridgeError("cdp engine not configured")
        call = getattr(engine, method, None)
        if not callable(call):
            raise BridgeError(f"cdp engine does not support {method}")
        return _json(await call(prompt))


__all__ = [
    "MCPServer",
    "Router",
    "Bridge",
    "TOOL_NAMES",
    "PROTOCOL_VERSION",
]
