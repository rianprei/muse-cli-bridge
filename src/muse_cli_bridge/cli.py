"""Command-line entry point for muse-cli-bridge.

``exec``, ``doctor``, ``route``, ``serve`` (HTTP / MCP stdio / ACP pass-through),
``chat`` and ``tui`` are all implemented here. ``chat``/``tui`` delegate to
``muse-cli tui`` by default and launch the vendored OpenTUI app with ``--pro``
or ``MUSE_TUI_PRO=1``. Every path that creates an engine closes it in a
``finally`` block, and no path ever prints an upstream exception string:
errors become fixed messages keyed by status code.
"""

from __future__ import annotations

import argparse
import asyncio
import getpass
import inspect
import json
import logging
import os
import shutil
import sys
from collections.abc import AsyncIterator, Awaitable, Callable
from pathlib import Path
from typing import Any

from .auth import Credential, discover_credentials
from .devices import DEFAULT_DEVICE_STATE_PATH
from .engines.official import OfficialCliEngine
from .errors import BridgeError, EngineUnavailable
from .models import ChatRequest, Chunk, Engine, Health
from .router import Router
from .server import DEFAULT_BIND, create_app

# Fixed, status-keyed messages. Upstream error text can carry cookie/token
# values, so ``str(exc)`` is never printed by ``main()``.
_STATUS_MESSAGES: dict[int, str] = {
    400: "invalid bind address",
    401: "authentication required",
    502: "all engines failed",
    503: "engine unavailable",
}

_JSONRPC_INVALID_REQUEST = -32600
_JSONRPC_INTERNAL_ERROR = -32603

log = logging.getLogger(__name__)


def _safe_message(exc: BridgeError) -> str:
    """Secret-free CLI message derived only from the error's status code."""
    return _STATUS_MESSAGES.get(exc.status_code, "internal error")


def _safe_code(exc: BaseException) -> str:
    """Only emit a domain error's fixed code, never its text (it may quote a token).

    Collaborators (``AuthError``, ``ToolError``, ``AutostartError``) carry a
    content-free ``code`` token by contract. Anything else degrades to one fixed
    message so a malformed exception can never echo a credential value.
    """
    code = getattr(exc, "code", None)
    if (
        isinstance(code, str)
        and 0 < len(code) <= 64
        and all(char.islower() or char.isdigit() or char == "_" for char in code)
    ):
        return code
    return "internal error"


def _json_line(value: Any) -> str:
    """One deterministic JSON line: sorted keys, UTF-8 kept, no raw exception text."""
    return json.dumps(value, ensure_ascii=False, sort_keys=True, default=str)


def _chunk_frame(chunk: Chunk) -> dict[str, Any]:
    """``exec --json`` view of a chunk; error payloads are engine-supplied.

    An upstream exception string can carry a cookie or token, so an error chunk
    is reduced to a fixed marker: the exit status stays visible, the data does
    not. Success chunks keep their typed text/data for machine consumers.
    """
    if chunk.kind == "error":
        return {"kind": "error", "text": "engine error", "data": {}}
    return {"kind": chunk.kind, "text": chunk.text, "data": chunk.data}


def _engine_for(name: str) -> Engine:
    """Single factory seam; tests replace this to inject an engine double.

    Noise and CDP are imported lazily so CLI startup stays light; both
    constructors and health probes are offline-safe.
    """
    if name == "official":
        return OfficialCliEngine()
    if name == "noise":
        from .engines.noise import NoiseEngine

        return NoiseEngine()
    if name == "cdp":
        from .engines.cdp import CdpEngine

        return CdpEngine()
    raise EngineUnavailable("unknown engine")


def _all_engines() -> dict[str, Engine]:
    """Construct the three real engines (imported lazily to keep CLI startup light)."""
    from .engines.cdp import CdpEngine
    from .engines.noise import NoiseEngine

    # muse.ai (Noise-XX) first: it is the account the bridge logs in with.
    # Muse Code (`official`) is opt-in via --engine official.
    return {
        "noise": NoiseEngine(),
        "cdp": CdpEngine(),
        "official": OfficialCliEngine(),
    }


def _close_engines(engines: dict[str, Engine]) -> None:
    """Best-effort close of every engine; cleanup never masks the real outcome."""
    for engine in engines.values():
        close = getattr(engine, "close", None)
        if not callable(close):
            continue
        try:
            result = close()
            if inspect.isawaitable(result):
                asyncio.run(result)
        except Exception:  # noqa: BLE001 - cleanup must never raise
            pass


async def _aclose_engines(engines: dict[str, Engine]) -> None:
    """Async counterpart of :func:`_close_engines` for a running event loop.

    ``asyncio.run()`` cannot be used from inside the server's loop, so the
    per-request shim awaits engine closers directly.
    """
    for engine in engines.values():
        close = getattr(engine, "close", None)
        if not callable(close):
            continue
        try:
            result = close()
            if inspect.isawaitable(result):
                await result
        except Exception:  # noqa: BLE001 - cleanup must never raise
            pass


class PerRequestRouter:
    """Router shim that gives every HTTP request its own engine set.

    ``Router.stream()`` closes the engines it uses when a stream ends. If all
    requests shared one engine set, one request's completion (or disconnect)
    would terminate another request's subprocess or client. Each ``stream()``
    call therefore builds fresh engines through *factory*, delegates to a real
    :class:`Router`, and closes exactly those engines in its own ``finally``.
    """

    def __init__(self, factory: Callable[[], dict[str, Engine]] | None = None) -> None:
        self._factory = factory if factory is not None else _all_engines

    async def stream(self, req: ChatRequest) -> AsyncIterator[Chunk]:
        engines = self._factory()
        try:
            router = Router(engines)
            async for chunk in router.stream(req):
                yield chunk
        finally:
            await _aclose_engines(engines)


async def _collect(engine: Engine, req: ChatRequest) -> list[Chunk]:
    """Consume an engine stream, always closing the engine afterwards."""
    chunks: list[Chunk] = []
    try:
        async for chunk in engine.chat(req):
            chunks.append(chunk)
    finally:
        await engine.close()
    return chunks


def _exec(args: argparse.Namespace) -> int:
    prompt = args.prompt
    if not isinstance(prompt, str) or not prompt.strip():
        print("error: a prompt is required", file=sys.stderr)
        return 1
    engine = _engine_for(args.engine)
    req = ChatRequest(
        messages=[{"role": "user", "content": prompt}],
        model=args.model,
        stream=True,
    )
    chunks = asyncio.run(_collect(engine, req))
    has_error = any(chunk.kind == "error" for chunk in chunks)

    if args.json:
        for chunk in chunks:
            print(_json_line(_chunk_frame(chunk)))
    else:
        for chunk in chunks:
            if chunk.kind == "final":
                print(chunk.text)

    if has_error:
        # No chunk data on stderr: it is engine-supplied and may be arbitrary.
        print("exec failed: engine emitted an error chunk", file=sys.stderr)
        return 1
    return 0


def _with_credential_status(health: Health, cred: Credential) -> Health:
    """Let credential metadata downgrade a health result; never read contents."""
    if not cred.present:
        return Health(status="missing_auth", detail="credential file not found")
    if not cred.mode_ok:
        return Health(status="degraded", detail="credential mode is not 0600")
    return health


def _credential_health(cred: Credential) -> Health:
    """Status for an engine without an implementation, from metadata only."""
    return _with_credential_status(
        Health(status="unavailable", detail="engine not wired up yet"), cred
    )


def _doctor() -> int:
    for name, cred in discover_credentials().items():
        engine: Engine | None = None
        try:
            engine = _engine_for(name)
            health = _with_credential_status(asyncio.run(engine.health()), cred)
        except (BridgeError, NotImplementedError):
            health = _credential_health(cred)
        finally:
            if engine is not None:
                _close_engines({name: engine})
        detail = f" - {health.detail}" if health.detail else ""
        print(f"{name}: {health.status}{detail}")
    return 0


def _route(args: argparse.Namespace) -> int:
    """Print ``<engine>: <rule>`` without probing health or spawning a process."""
    prompt = args.prompt
    if not isinstance(prompt, str) or not prompt.strip():
        print("error: a prompt is required", file=sys.stderr)
        return 1
    engines = _all_engines()
    try:
        router = Router(engines)
        req = ChatRequest(
            messages=[{"role": "user", "content": prompt}], stream=False
        )
        print(router.explain(req))
        return 0
    finally:
        _close_engines(engines)


def _parse_bind(value: str) -> tuple[str, int]:
    """Parse ``host:port``; reject anything that is not an explicit bind."""
    try:
        host, raw_port = value.rsplit(":", 1)
        port = int(raw_port)
    except (ValueError, AttributeError):
        raise BridgeError("invalid bind address", status_code=400) from None
    if not host or not 0 <= port <= 65535:
        raise BridgeError("invalid bind address", status_code=400)
    return host, port


def _jsonrpc_error(request_id: Any, code: int, message: str) -> dict[str, Any]:
    """Build a JSON-RPC error frame with only fixed, secret-free text."""
    return {"jsonrpc": "2.0", "id": request_id, "error": {"code": code, "message": message}}


def _write_mcp_frame(frame: dict[str, Any]) -> None:
    sys.stdout.write(json.dumps(frame, ensure_ascii=False) + "\n")
    sys.stdout.flush()


async def _mcp_serve(server: Any) -> None:
    """Newline-delimited JSON-RPC over stdin/stdout (one frame per line)."""
    while True:
        line = await asyncio.to_thread(sys.stdin.readline)
        if not line:  # EOF
            return
        line = line.strip()
        if not line:
            continue
        try:
            frame = json.loads(line)
        except (ValueError, UnicodeDecodeError):
            _write_mcp_frame(_jsonrpc_error(None, _JSONRPC_INVALID_REQUEST, "Invalid Request"))
            continue

        request_id = frame.get("id") if isinstance(frame, dict) else None
        # MCP frames must be labeled JSON-RPC 2.0; never hand a mislabeled frame
        # to the adapter, and never echo the frame back (it may hold a secret).
        if not isinstance(frame, dict) or frame.get("jsonrpc") != "2.0":
            _write_mcp_frame(
                _jsonrpc_error(request_id, _JSONRPC_INVALID_REQUEST, "Invalid Request")
            )
            continue

        try:
            response = await server.handle(frame)
        except BridgeError:
            response = _jsonrpc_error(request_id, _JSONRPC_INTERNAL_ERROR, "internal error")
        except Exception:  # noqa: BLE001 - never leak upstream details
            response = _jsonrpc_error(request_id, _JSONRPC_INTERNAL_ERROR, "internal error")

        # Notifications (e.g. notifications/initialized) return {}: JSON-RPC
        # forbids answering them, so skip empty frames instead of writing "{}".
        if response:
            _write_mcp_frame(response)


def _serve_mcp() -> int:
    # Build through the same factory as `tool call`: every advertised tool must
    # find its collaborator (bridge, workflow, event log, hooks), and cleanup
    # must reap background agents as well as the engine set.
    server, cleanup = _cli_mcp_server()
    try:
        asyncio.run(_mcp_serve(server))
    except KeyboardInterrupt:
        return 0
    finally:
        asyncio.run(cleanup())
    return 0


def _serve_http(bind: str) -> int:
    import uvicorn

    host, port = _parse_bind(bind)
    # Own an engine set for the server lifecycle, but give each request its own
    # engines through the shim: Router.stream() closes what it uses per request.
    engines = _all_engines()
    try:
        uvicorn.run(create_app(PerRequestRouter()), host=host, port=port)
    except KeyboardInterrupt:
        return 0
    finally:
        _close_engines(engines)
    return 0


def _passthrough_args(args: argparse.Namespace) -> list[str]:
    """Extra arguments for the official CLI; argparse's REMAINDER keeps a leading ``--``."""
    extra = list(getattr(args, "passthrough", []) or [])
    if extra and extra[0] == "--":
        extra = extra[1:]
    return extra


def _serve_acp(args: argparse.Namespace) -> int:
    """Hand stdio over to the official CLI's ACP server (true pass-through)."""
    os.execvp("muse", ["muse", "acp", *_passthrough_args(args)])
    return 0


def _serve(args: argparse.Namespace) -> int:
    if args.acp:
        return _serve_acp(args)
    if args.mcp:
        return _serve_mcp()
    return _serve_http(args.http or DEFAULT_BIND)


async def _chat_repl(engine: Engine) -> int:
    """Minimal local REPL used when a non-official engine was selected."""
    history: list[dict[str, Any]] = []
    while True:
        try:
            line = await asyncio.to_thread(input, "> ")
        except EOFError:
            return 0
        text = line.strip()
        if not text:
            continue
        if text in ("/quit", "exit", "quit"):
            return 0
        history.append({"role": "user", "content": text})
        req = ChatRequest(messages=list(history), stream=True)
        parts: list[str] = []
        final = ""
        async for chunk in engine.chat(req):
            if chunk.kind == "text_delta" and chunk.text:
                parts.append(chunk.text)
                print(chunk.text, end="", flush=True)
            elif chunk.kind == "final":
                final = chunk.text
            elif chunk.kind == "error":
                print("error: engine emitted an error chunk", file=sys.stderr)
        if not parts and final:
            print(final, end="", flush=True)
        answer = "".join(parts) or final
        if answer:
            history.append({"role": "assistant", "content": answer})
        print(flush=True)


_PRO_ENV_VAR = "MUSE_TUI_PRO"


def _pro_requested(args: argparse.Namespace) -> bool:
    """Vendored TUI selected by ``--pro`` or ``MUSE_TUI_PRO=1``."""
    return bool(getattr(args, "pro", False)) or os.environ.get(_PRO_ENV_VAR) == "1"


def _child_python() -> str:
    """Interpreter the TUI must spawn for ``python -m muse_cli_bridge``.

    An explicit, non-blank operator override wins. A blank override is treated
    as absent: the TUI falls back to plain ``python3`` on a blank value, which
    would import the wrong bridge (or none at all). Otherwise use the Python
    running this CLI: it owns our package in a tool/venv install.
    """
    override = os.environ.get("MUSE_CLI_PYTHON")
    if isinstance(override, str) and override.strip():
        return override
    return sys.executable or shutil.which("python3") or "python3"


def launch_pro_tui(extra: list[str]) -> int:
    """Replace this process with the vendored OpenTUI app, forwarding ``extra``.

    ``bun`` is resolved through PATH so the caller controls the runtime. The
    entry point is ``<subproject>/muse-tui/src/main.tsx``: two parents up from
    the package directory that holds this module. Before handing over, the
    environment is primed so the TUI's Python child imports *our* bridge module
    (see ``MUSE_CLI_PYTHON``/``PYTHONPATH`` below). ``execvp`` never returns on
    success; the final ``return 0`` is reachable only with a stubbed ``execvp``.
    """
    bun = shutil.which("bun")
    if not bun:
        print("error: bun is required for the pro TUI", file=sys.stderr)
        return 1
    entry = Path(__file__).resolve().parents[2] / "muse-tui" / "src" / "main.tsx"
    if not entry.is_file():
        # A wheel install has no vendored TUI assets: fail with a fixed line
        # instead of letting bun print a path-bearing stack trace.
        print("error: pro TUI assets are not installed", file=sys.stderr)
        return 1
    # The TUI spawns `python -m muse_cli_bridge`. Point it at the interpreter
    # actually running this CLI (the uv tool/venv Python owns our package), and
    # put our src-layout tree first on PYTHONPATH so a source checkout works too.
    # An explicit, non-blank operator override always wins.
    os.environ["MUSE_CLI_PYTHON"] = _child_python()
    src = str(Path(__file__).resolve().parents[1])
    existing = os.environ.get("PYTHONPATH", "")
    paths = [src] + ([existing] if existing else [])
    os.environ["PYTHONPATH"] = os.pathsep.join(paths)
    os.execvp(bun, [bun, str(entry), *extra])
    return 0


def _chat(args: argparse.Namespace) -> int:
    extra = _passthrough_args(args)
    if _pro_requested(args):
        return launch_pro_tui(extra)
    name = args.engine or "noise"
    if name == "official":
        # Muse Code uses a Meta account (auth.meta.com) — explicit opt-in only.
        os.execvp("muse", ["muse", *extra])
        return 0
    if name in ("noise", "muse") and shutil.which("muse-cli"):
        # muse-cli is the personal muse.ai agent CLI: same cookies we exported,
        # full-screen OpenTUI and all of its own commands.
        os.execvp("muse-cli", ["muse-cli", "tui", *extra])
        return 0

    engines = _all_engines()
    engine = engines.get(name)
    if engine is None:
        raise EngineUnavailable("unknown engine")
    try:
        asyncio.run(_chat_repl(engine))
    except KeyboardInterrupt:
        print()
        return 0
    finally:
        _close_engines(engines)
    return 0


# --- Task 10: extensibility subcommands --------------------------------------

_CONFIG_DIR = Path.home() / ".config" / "muse-cli-bridge"
_AUTOMATIONS_PATH = _CONFIG_DIR / "automations.jsonl"


def _hooks_factory() -> Any:
    """Factory seam for ``hook list``; tests replace it with a temp-path Hooks."""
    from .tools import Hooks

    return Hooks()


def _automation_store_factory() -> Any:
    """Factory seam for the automation subcommands."""
    from .automations import AutomationStore

    return AutomationStore(_AUTOMATIONS_PATH)


def _device_manager_factory() -> Any:
    """Factory seam for the device subcommands."""
    from .devices import DeviceManager

    return DeviceManager(DEFAULT_DEVICE_STATE_PATH)


def _device_auth_factory() -> Any:
    """Factory seam for the real enrolment commands."""
    from .device.auth import DeviceAuth

    return DeviceAuth(DEFAULT_DEVICE_STATE_PATH)


def _refresh_device_credentials() -> dict[str, str] | None:
    """Best-effort token renewal; return a fresh vm pair on success.

    Used at daemon/TUI startup and once on a link ``connection_failed``. A
    failure keeps the saved state and logs a fixed code only: an auth error or
    a client exception can quote a token value in its text.
    """
    from .device.auth import AuthError

    auth = _device_auth_factory()
    refresh = getattr(auth, "refresh", None)
    if not callable(refresh):  # an injected offline stub
        return None
    try:
        refresh()
        credentials = auth.vm_credentials()
    except AuthError as exc:
        log.warning("device refresh failed: %s", exc.code)
        return None
    except Exception:  # noqa: BLE001 - never surface a credential-bearing error
        log.warning("device refresh failed")
        return None
    if (
        isinstance(credentials, dict)
        and isinstance(credentials.get("vm_id"), str)
        and isinstance(credentials.get("vm_auth_token"), str)
    ):
        return {"vm_id": credentials["vm_id"], "vm_auth_token": credentials["vm_auth_token"]}
    log.warning("device refresh rejected")
    return None


class _ApprovalOnlyEngine:
    """Placeholder Engine: the daemon needs a Workflow for approvals only."""

    name = "offline"

    def capabilities(self) -> frozenset[str]:
        return frozenset()

    async def health(self) -> Health:
        return Health(status="ok")

    async def chat(self, req: ChatRequest) -> AsyncIterator[Chunk]:
        if False:  # pragma: no cover - keeps this an async iterator
            yield Chunk(kind="final")
        return

    async def close(self) -> None:
        return None


def _device_workflow_factory(workspace: Path | None = None) -> Any:
    """Build the shared approval inbox used by the daemon and CLI commands."""
    from .workflow import DEFAULT_APPROVAL_PATH, DEFAULT_EVENT_LOG_PATH, EventLog, Workflow

    root = workspace if workspace is not None else Path.cwd()
    return Workflow(
        _ApprovalOnlyEngine(),
        EventLog(DEFAULT_EVENT_LOG_PATH),
        workdir=root,
        approval_path=DEFAULT_APPROVAL_PATH,
    )


def _device_approval_channel(workflow: Any) -> Callable[[str, str], Awaitable[Any]]:
    """Surface local approvals; a separate CLI process supplies the decision."""

    async def on_approval(approval_id: str, _command: str) -> None:
        items = {item["approval_id"]: item for item in workflow.pending_approvals()}
        item = items.get(approval_id, {"detail": "detail unavailable"})
        # The detail is already redacted by DeviceTools and the workflow.
        print(f"pending approval {approval_id}: {item['detail']}", file=sys.stderr)
        print(
            "review with `device approvals`, decide with "
            f"`device approve {approval_id}`",
            file=sys.stderr,
        )
        if sys.stdin.isatty():
            try:
                answer = await asyncio.to_thread(
                    input, f"approve {approval_id}? [y/N]: "
                )
                decision = "yes" if answer.strip().lower() in {"y", "yes"} else "no"
                await workflow.approve(approval_id, decision)
            except (EOFError, KeyboardInterrupt, OSError):
                pass  # no-echo failure is a denial; the prompt never leaks

    return on_approval


def _device_link_factory(
    workspace: Path | list[Path] | None = None,
    *,
    once: bool = False,
    workflow: Any = None,
    on_approval: Any = None,
) -> Any:
    """Build the real device link with an injected workspace and audit log.

    The pro TUI passes its own workflow (so approvals appear in the panel) and
    its own approval callback. The standalone CLI keeps the legacy defaults.
    """
    from .device.dedupe import DEFAULT_DEDUPE_PATH
    from .device.link import DeviceLink
    from .device.tools import DeviceTools, _validate_roots, load_workspace_roots

    auth = _device_auth_factory()
    vm = auth.vm_credentials()
    # Explicit --workspace flags (the autostart unit passes one per root) are
    # validated together; without them the daemon honours the 0600
    # workspaces.json allowlist (defaulting to cwd).
    if isinstance(workspace, (list, tuple)):
        roots = _validate_roots([Path(item) for item in workspace])
    else:
        roots = load_workspace_roots(workspace)
    root = roots[0]
    if workflow is None:
        workflow = _device_workflow_factory(root)
    channel = on_approval if on_approval is not None else _device_approval_channel(workflow)
    tools = DeviceTools(
        allowed_roots=roots,
        workflow=workflow,
        event_log=workflow.log,
        on_approval=channel,
        # The embedded TUI daemon has no --workspace flags, so its roots are
        # config-backed and must follow TUI workspace add/remove edits live.
        # An autostart daemon (explicit flags) keeps its fixed roots instead.
        config_backed=workspace is None,
    )
    return DeviceLink(
        vm,
        auth.node_id(),
        tools=tools,
        event_log=workflow.log,
        workspace=root,
        once=once,
        dedupe_path=DEFAULT_DEDUPE_PATH,
        on_connection_failed=_refresh_device_credentials,
    )


def _tool_registry_factory() -> Any:
    """Factory seam for ``tool list|call`` (single source with the MCP server)."""
    from .tools import build_tool_registry

    return build_tool_registry(_cli_tool_dispatch)


def _cli_mcp_server() -> tuple[Any, Callable[[], Awaitable[None]]]:
    """Build collaborators for ``tool call`` and return an async cleanup closure.

    Engines are constructed lazily so ``tool list`` stays offline and light.
    The bridge owns no engine here (the workflow holds one), so closing it and
    then the engine set cannot double-close a subprocess. Cleanup uses the
    async engine closer because the registry awaits its handler in a loop.
    """
    from .adapters.mcp import MCPServer
    from .tui_bridge import TuiBridge
    from .workflow import DEFAULT_EVENT_LOG_PATH, EventLog, Workflow

    engines = _all_engines()
    engine = engines.get("noise")
    log = EventLog(DEFAULT_EVENT_LOG_PATH)
    # The workspace the CLI was launched from is the workdir for git worktrees.
    workflow = (
        Workflow(engine, log, workdir=Path.cwd()) if engine is not None else None
    )
    bridge = TuiBridge(workflow=workflow, event_log=log)
    server = MCPServer(
        Router(engines), engines, bridge=bridge, workflow=workflow, hooks=_hooks_factory()
    )

    async def cleanup() -> None:
        try:
            await bridge.close()
        finally:
            await _aclose_engines(engines)

    return server, cleanup


async def _cli_tool_dispatch(name: str, args: dict[str, Any]) -> Any:
    """Dispatch a CLI tool call through the MCP server's public frame API."""
    server, cleanup = _cli_mcp_server()
    try:
        frame = await server.handle(
            {
                "jsonrpc": "2.0",
                "id": 1,
                "method": "tools/call",
                "params": {"name": name, "arguments": args},
            }
        )
    finally:
        await cleanup()
    result = frame.get("result") or {}
    if "error" in frame or result.get("isError"):
        # MCP already uses fixed, secret-free text; never echo a caller value.
        raise BridgeError("internal error", status_code=502)
    content = result.get("content") or []
    return content[0].get("text", "") if content and isinstance(content[0], dict) else ""


def _print_value(value: Any, as_json: bool) -> None:
    """Print one value; ``--json`` always produces one machine-readable line."""
    if as_json or not isinstance(value, str):
        print(_json_line(value))
    else:
        print(value)


def _parse_tool_args(items: list[str]) -> dict[str, Any]:
    """Parse ``key=value`` CLI arguments; JSON literals keep their type."""
    args: dict[str, Any] = {}
    for item in items:
        key, sep, raw = item.partition("=")
        if not sep or not key:
            raise ValueError("arguments must be key=value")
        try:
            args[key] = json.loads(raw)
        except ValueError:
            args[key] = raw
    return args


def _tool_list(args: argparse.Namespace) -> int:
    registry = _tool_registry_factory()
    for tool in registry.list():
        if args.json:
            print(
                _json_line(
                    {
                        "name": tool.name,
                        "description": tool.description,
                        "input_schema": tool.input_schema,
                    }
                )
            )
        else:
            print(f"{tool.name}\t{tool.description}")
    return 0


def _tool_call(args: argparse.Namespace) -> int:
    registry = _tool_registry_factory()
    if args.name not in registry.names():
        print("error: unknown tool", file=sys.stderr)
        return 1
    try:
        call_args = _parse_tool_args(args.arg)
        result = asyncio.run(registry.call(args.name, call_args))
    except BridgeError:
        # Fixed message: an adapter failure must not carry upstream text.
        print("error: tool call failed", file=sys.stderr)
        return 1
    except (ValueError, TypeError):
        print("error: invalid arguments", file=sys.stderr)
        return 1
    _print_value(result, args.json)
    return 0


def _hook_list(args: argparse.Namespace) -> int:
    from .tools import HOOK_PHASES

    hooks = _hooks_factory()
    for phase in HOOK_PHASES:
        names = hooks.names(phase)
        if args.json:
            print(_json_line({"phase": phase, "names": names}))
        else:
            print(f"{phase}: {', '.join(names) if names else '(none)'}")
    return 0


def _automation_add(args: argparse.Namespace) -> int:
    store = _automation_store_factory()
    try:
        record = store.add(
            args.name,
            args.command,
            due_at=args.due_at,
            interval=args.interval,
        )
    except ValueError:
        print("error: invalid automation", file=sys.stderr)
        return 1
    _print_value(record, args.json)
    return 0


def _automation_list(args: argparse.Namespace) -> int:
    for record in _automation_store_factory().list():
        _print_value(record, args.json)
    return 0


def _automation_run(args: argparse.Namespace) -> int:
    records = asyncio.run(_automation_store_factory().run_due(now=args.now))
    for record in records:
        _print_value(record, args.json)
    return 0


def _device_enroll(args: argparse.Namespace) -> int:
    from .device.auth import AuthError

    otp: str | None = None
    if args.contact is None:
        # The code is read without echo: it never appears in argv, a log or an
        # error message. A bare `device enroll` confirms a pending login.
        try:
            otp = getpass.getpass("verification code: ")
        except (EOFError, KeyboardInterrupt, OSError):
            print("error: could not read verification code", file=sys.stderr)
            return 1
        if not otp.strip():
            print("error: verification code required", file=sys.stderr)
            return 1
    try:
        result = asyncio.run(_device_auth_factory().enroll(contact=args.contact, otp=otp))
    except AuthError:
        print("error: device enrolment failed", file=sys.stderr)
        return 1
    _print_value(result, args.json)
    return 0


def _device_approvals(args: argparse.Namespace) -> int:
    pending = _device_workflow_factory().pending_approvals()
    if args.json:
        print(_json_line(pending))
    elif not pending:
        print("no pending device approvals")
    else:
        for item in pending:
            print(f"{item['approval_id']}  {item['action']}")
            print(f"    {item['detail']}")
    return 0


def _device_approve(args: argparse.Namespace) -> int:
    if not isinstance(args.approval_id, str) or not args.approval_id.strip():
        print("error: unknown approval", file=sys.stderr)
        return 1
    if args.yes:
        decision = "yes"
    elif args.no:
        decision = "no"
    elif args.json:
        # Machine mode never prompts: input() would write its prompt to stdout
        # and pollute the JSON line. An absent decision fails closed instead.
        print("error: --yes or --no is required with --json", file=sys.stderr)
        return 1
    else:
        try:
            answer = input("approve this action? [y/N]: ").strip().lower()
        except (EOFError, KeyboardInterrupt, OSError):
            print("error: could not read approval decision", file=sys.stderr)
            return 1
        decision = "yes" if answer in {"y", "yes", "approve"} else "no"

    workflow = _device_workflow_factory()
    pending = {item["approval_id"]: item for item in workflow.pending_approvals()}
    item = pending.get(args.approval_id)
    if item is None:
        print("error: unknown approval", file=sys.stderr)
        return 1
    if not args.json:
        print(f"{item['approval_id']}: {item['detail']}", file=sys.stderr)
    result = asyncio.run(workflow.approve(args.approval_id, decision))
    _print_value(result, args.json)
    return 0 if result.get("status") in {"approved", "denied"} else 1


def _refresh_result(result: Any) -> dict[str, Any]:
    """Whitelist the refresh status so no token/id from a collaborator is echoed."""
    status = result.get("status") if isinstance(result, dict) else None
    clean_status = (
        status
        if isinstance(status, str)
        and 0 < len(status) <= 32
        and all(char.islower() or char.isdigit() or char == "_" for char in status)
        else "refreshed"
    )
    return {
        "status": clean_status,
        "enrolled": bool(result.get("enrolled")) if isinstance(result, dict) else False,
        "message": "device token refreshed",
    }


def _device_refresh(args: argparse.Namespace) -> int:
    from .device.auth import AuthError

    auth = _device_auth_factory()
    refresh = getattr(auth, "refresh", None)
    if not callable(refresh):  # an injected offline stub
        print("error: device refresh unavailable", file=sys.stderr)
        return 1
    try:
        result = refresh()
    except AuthError as exc:
        # Only the fixed code reaches stderr; no token value can leak.
        print(f"error: {_safe_code(exc)}", file=sys.stderr)
        return 1
    if getattr(args, "json", False):
        print(_json_line(_refresh_result(result)))
    else:
        print("device token refreshed")
    return 0


def _device_daemon(args: argparse.Namespace) -> int:
    from .device.auth import AuthError
    from .device.tools import ToolError

    # A paired device token expires; renew it best-effort before connecting so
    # the link does not loop on a stale vm_auth_token. Failures keep old state.
    _refresh_device_credentials()

    raw_workspaces = list(getattr(args, "workspace", None) or [])
    # Path("") silently becomes cwd; reject empty/non-string flags up front so
    # a typo cannot widen the daemon's allowlist to the launch directory.
    if any(not isinstance(item, str) or not item.strip() for item in raw_workspaces):
        print("error: invalid workspace", file=sys.stderr)
        return 1
    workspace: Path | list[Path] | None = (
        [Path(item) for item in raw_workspaces] if raw_workspaces else None
    )
    try:
        link = _device_link_factory(workspace, once=args.once)
    except AuthError:
        print("error: device is not enrolled; run `device enroll --contact EMAIL`", file=sys.stderr)
        return 1
    except ToolError as exc:
        # A rejected root is a fixed, content-free code, never the raw path.
        print(f"error: {_safe_code(exc)}", file=sys.stderr)
        return 1
    try:
        asyncio.run(link.run())
    except KeyboardInterrupt:
        pass
    finally:
        asyncio.run(link.close())
    return 0


def _device_autostart(args: argparse.Namespace) -> int:
    """Install/inspect/remove the headless daemon's systemd --user unit.

    This writes a unit file only. Enabling and starting are explicit user steps:
    the two ``systemctl --user`` commands are printed, never executed here.
    """
    from .device.autostart import (
        INSTALL_COMMANDS,
        REMOVE_COMMANDS,
        AutostartError,
        install,
        remove,
        status,
    )

    action = args.autostart_command
    commands: tuple[str, ...] = ()
    try:
        if action == "install":
            result = install()
            commands = INSTALL_COMMANDS
        elif action == "status":
            result = status()
        else:
            result = remove()
            commands = REMOVE_COMMANDS
    except AutostartError as exc:
        # Fixed, content-free text: the code never carries a path or token.
        print(f"error: autostart {exc.code.replace('_', ' ')}", file=sys.stderr)
        return 1
    _print_value(result, args.json)
    for command in commands:
        print(command, file=sys.stderr if args.json else sys.stdout)
    return 0


def _device_status(args: argparse.Namespace) -> int:
    status = dict(_device_manager_factory().status())
    status["enrollment"] = _device_auth_factory().status()
    _print_value(status, args.json)
    return 0


def _device_mode(args: argparse.Namespace) -> int:
    """Read or set the persisted device approval posture (no secrets)."""
    from .device.tools import ToolError, load_approval_mode, save_approval_mode

    requested = getattr(args, "mode", None)
    if requested is None:
        result = {"mode": load_approval_mode()}
    else:
        try:
            result = {"mode": save_approval_mode(requested)}
        except ToolError as exc:
            print(f"error: {exc.code}", file=sys.stderr)
            return 1
    _print_value(result, args.json)
    return 0


def _trace(args: argparse.Namespace) -> int:
    """Read or set the live model-activity trace mode (local only)."""
    from .trace_config import set_trace_enabled, trace_enabled

    value = getattr(args, "value", None)
    if value is None or value == "status":
        result: dict[str, Any] = {"enabled": trace_enabled()}
    else:
        try:
            result = set_trace_enabled(value in {"on", "true", "1", "yes"})
        except (OSError, ValueError):
            print("error: trace_config_write_failed", file=sys.stderr)
            return 1
    if getattr(args, "json", False):
        print(json.dumps(result, sort_keys=True))
    else:
        print(f"trace: {'on' if result['enabled'] else 'off'}")
    return 0


def _device_register(args: argparse.Namespace) -> int:
    result = asyncio.run(_device_manager_factory().register(confirm=args.yes))
    if result.get("status") == "confirmation_required":
        print("error: device registration requires --yes; nothing was changed", file=sys.stderr)
    _print_value(result, args.json)
    return 1 if result.get("status") == "registration_failed" else 0


_DEVICE_MODE_HELP = """\
Approval posture persisted in ~/.config/muse-cli-bridge/approval.json (no secrets).

  on-request  default and fail-closed: every mutating device action asks a human.
  trusted     auto-approves in-workspace FILE edits only; shell commands still ask.
  auto        executes every device command, including shell, with no approval ask.
              An explicit operator opt-in; leave it unset unless that is intended.

Omit MODE to read the current value. Invalid modes are rejected, never defaulted
to a permissive value.
"""

_DEVICE_HELP_EPILOG = """\
device commands:
  device mode [on-request|trusted|auto]   read (no arg) or set the approval posture.
                                          `device mode auto` disables all prompts.
  device autostart install|status|remove  write/inspect/remove the daemon user unit.
  device daemon [--workspace DIR]...      headless link; --once exits after a drop.
"""


def _build_parser() -> argparse.ArgumentParser:
    parser = argparse.ArgumentParser(
        prog="muse-cli-bridge",
        description="CLI-first bridge to muse.ai with pluggable engines",
    )
    subparsers = parser.add_subparsers(dest="command", required=True)

    exec_parser = subparsers.add_parser("exec", help="run one prompt and print its answer")
    exec_parser.add_argument("prompt")
    exec_parser.add_argument("--engine", default="noise")
    exec_parser.add_argument("--model")
    output = exec_parser.add_mutually_exclusive_group()
    output.add_argument("--json", action="store_true", help="print one JSON line per chunk")
    output.add_argument("--text", action="store_true", help="print only final text (default)")
    exec_parser.set_defaults(func=_exec)

    doctor_parser = subparsers.add_parser("doctor", help="report engine and credential status")
    doctor_parser.set_defaults(func=lambda args: _doctor())

    route_parser = subparsers.add_parser("route", help="explain the engine a prompt would choose")
    route_parser.add_argument("prompt", nargs="?")
    route_parser.add_argument("--explain", action="store_true")
    route_parser.set_defaults(func=_route)

    serve_parser = subparsers.add_parser("serve", help="run an HTTP, MCP stdio or ACP server")
    mode = serve_parser.add_mutually_exclusive_group()
    mode.add_argument(
        "--http",
        nargs="?",
        const=DEFAULT_BIND,
        help=f"serve OpenAI + Anthropic HTTP (default {DEFAULT_BIND})",
    )
    mode.add_argument("--mcp", action="store_true", help="serve MCP over stdin/stdout")
    mode.add_argument("--acp", action="store_true", help="pass stdio through to `muse acp`")
    serve_parser.add_argument(
        "passthrough", nargs=argparse.REMAINDER, help="extra arguments for `muse acp`"
    )
    serve_parser.set_defaults(func=_serve)

    chat_parser = subparsers.add_parser("chat", help="interactive muse.ai TUI (muse-cli by default)")
    chat_parser.add_argument("--engine")
    chat_parser.add_argument(
        "--pro", action="store_true", help="launch the vendored TUI (needs bun)"
    )
    chat_parser.add_argument("passthrough", nargs=argparse.REMAINDER, help="extra TUI arguments")
    chat_parser.set_defaults(func=_chat)

    tui_parser = subparsers.add_parser("tui", help="interactive muse.ai TUI (muse-cli by default)")
    tui_parser.add_argument("--engine")
    tui_parser.add_argument(
        "--pro", action="store_true", help="launch the vendored TUI (needs bun)"
    )
    tui_parser.add_argument("passthrough", nargs=argparse.REMAINDER, help="extra TUI arguments")
    tui_parser.set_defaults(func=_chat)

    trace_parser = subparsers.add_parser(
        "trace", help="show or set live model-activity tracing (on|off|status)"
    )
    trace_parser.add_argument(
        "value", nargs="?", default=None, choices=["on", "off", "status", "true", "false", "1", "0", "yes", "no"]
    )
    trace_parser.add_argument("--json", action="store_true")
    trace_parser.set_defaults(func=_trace)

    tool_parser = subparsers.add_parser("tool", help="inspect and call bridge tools")
    tool_sub = tool_parser.add_subparsers(dest="tool_command", required=True)
    tool_list = tool_sub.add_parser("list", help="list the canonical 16-tool registry")
    tool_list.add_argument("--json", action="store_true", help="print one JSON object per tool")
    tool_list.set_defaults(func=_tool_list)
    tool_call = tool_sub.add_parser("call", help="call one tool with key=value arguments")
    tool_call.add_argument("name")
    tool_call.add_argument("arg", nargs="*", help="key=value (JSON literals keep their type)")
    tool_call.add_argument("--json", action="store_true", help="print the raw result as JSON")
    tool_call.set_defaults(func=_tool_call)

    hook_parser = subparsers.add_parser("hook", help="inspect configured hooks")
    hook_sub = hook_parser.add_subparsers(dest="hook_command", required=True)
    hook_list = hook_sub.add_parser("list", help="list configured names per phase")
    hook_list.add_argument("--json", action="store_true", help="print one JSON object per phase")
    hook_list.set_defaults(func=_hook_list)

    automation_parser = subparsers.add_parser("automation", help="manage local automations")
    automation_sub = automation_parser.add_subparsers(dest="automation_command", required=True)
    a_list = automation_sub.add_parser("list", help="list stored automations")
    a_list.add_argument("--json", action="store_true")
    a_list.set_defaults(func=_automation_list)
    a_add = automation_sub.add_parser("add", help="store a private automation command")
    a_add.add_argument("name")
    a_add.add_argument("command")
    a_add.add_argument("--due-at", type=float, default=None)
    a_add.add_argument("--interval", type=float, default=None)
    a_add.add_argument("--json", action="store_true")
    a_add.set_defaults(func=_automation_add)
    a_run = automation_sub.add_parser("run", help="run due automations and reschedule them")
    a_run.add_argument("--now", type=float, default=None)
    a_run.add_argument("--json", action="store_true")
    a_run.set_defaults(func=_automation_run)

    device_parser = subparsers.add_parser(
        "device",
        help="Muse device enrolment, daemon and legacy local state",
        epilog=_DEVICE_HELP_EPILOG,
        formatter_class=argparse.RawDescriptionHelpFormatter,
    )
    device_sub = device_parser.add_subparsers(dest="device_command", required=True)
    d_status = device_sub.add_parser("status", help="report device state (read-only)")
    d_status.add_argument("--json", action="store_true")
    d_status.set_defaults(func=_device_status)
    d_refresh = device_sub.add_parser(
        "refresh", help="renew an expired device token (fixed, secret-free output)"
    )
    d_refresh.add_argument("--json", action="store_true")
    d_refresh.set_defaults(func=_device_refresh)
    d_mode = device_sub.add_parser(
        "mode",
        help="read or set approval posture: on-request | trusted | auto",
        description=_DEVICE_MODE_HELP,
        epilog="Example: muse-cli-bridge device mode auto --json",
        formatter_class=argparse.RawDescriptionHelpFormatter,
    )
    d_mode.add_argument(
        "mode",
        nargs="?",
        default=None,
        metavar="{on-request|trusted|auto}",
        help="omit to read the current mode; 'auto' runs every command without approval",
    )
    d_mode.add_argument("--json", action="store_true")
    d_mode.set_defaults(func=_device_mode)
    d_enroll = device_sub.add_parser(
        "enroll",
        help="enrol with Muse: --contact sends a code; bare reads it without echo",
    )
    d_enroll.add_argument("--contact", default=None, help="email or phone used on muse.ai")
    d_enroll.add_argument("--json", action="store_true")
    d_enroll.set_defaults(func=_device_enroll)
    d_approvals = device_sub.add_parser(
        "approvals", help="list pending device approvals with full details"
    )
    d_approvals.add_argument("--json", action="store_true")
    d_approvals.set_defaults(func=_device_approvals)
    d_approve = device_sub.add_parser(
        "approve", help="grant or deny a pending device approval"
    )
    d_approve.add_argument("approval_id")
    decision = d_approve.add_mutually_exclusive_group()
    decision.add_argument("--yes", action="store_true", help="grant without a prompt")
    decision.add_argument("--no", action="store_true", help="deny without a prompt")
    d_approve.add_argument("--json", action="store_true")
    d_approve.set_defaults(func=_device_approve)
    d_daemon = device_sub.add_parser(
        "daemon", help="serve Muse link.invoke calls on this PC"
    )
    d_daemon.add_argument(
        "--workspace",
        action="append",
        default=None,
        help="allowlisted root, repeatable (default: workspaces.json or cwd)",
    )
    d_daemon.add_argument("--once", action="store_true", help="exit after the link drops")
    d_daemon.set_defaults(func=_device_daemon)
    d_autostart = device_sub.add_parser(
        "autostart", help="install/status/remove the headless daemon user unit"
    )
    autostart_sub = d_autostart.add_subparsers(dest="autostart_command", required=True)
    for command_name, help_text in (
        ("install", "write ~/.config/systemd/user/muse-cli-bridge.service"),
        ("status", "report installed/enabled without secrets"),
        ("remove", "remove the unit and its enable symlink"),
    ):
        sub = autostart_sub.add_parser(command_name, help=help_text)
        sub.add_argument("--json", action="store_true")
        sub.set_defaults(func=_device_autostart)
    d_register = device_sub.add_parser(
        "register", help="legacy local-only registration (requires --yes)"
    )
    d_register.add_argument(
        "--yes", action="store_true", help="explicitly confirm the local state change"
    )
    d_register.add_argument("--json", action="store_true")
    d_register.set_defaults(func=_device_register)

    return parser


def main(argv: list[str] | None = None) -> int:
    """CLI entry point: dispatch to a subcommand and return a process exit code."""
    args = _build_parser().parse_args(argv)
    # Lazy: keep startup light; these are only needed for the fail-closed net.
    from .device.auth import AuthError
    from .device.autostart import AutostartError
    from .device.tools import ToolError

    try:
        return args.func(args)
    except BridgeError as exc:
        # One line on stderr, no traceback. The message is fixed and keyed by
        # status: a credential value inside str(exc) can never reach the user.
        print(f"error: {_safe_message(exc)}", file=sys.stderr)
        return 1
    except (AuthError, ToolError, AutostartError) as exc:
        # Last-resort fail-closed net for argument validation (e.g. a bad
        # --workspace) that escapes a handler. Only the fixed code is shown;
        # exception text can quote a token, path or approval detail.
        print(f"error: {_safe_code(exc)}", file=sys.stderr)
        return 1


if __name__ == "__main__":
    raise SystemExit(main())
