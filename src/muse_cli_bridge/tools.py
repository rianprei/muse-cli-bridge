"""Tool registry, hook dispatch and extensibility helpers for the bridge.

The :class:`ToolRegistry` is the **single source** for tool names, descriptions
and input schemas. The MCP adapter derives ``tools/list`` from it and the CLI
(added later) derives ``tool list|call`` from the very same registry, so a tool
is defined once.

Hooks are configured through ``~/.config/muse-cli-bridge/hooks.yaml``. Parsing
is best effort: a missing, unreadable or malformed file simply yields no hooks,
and a configured name with no registered callable is skipped. Hook callables
receive a ``sanitize``-filtered view of tool arguments, so a secret-bearing key
can never reach a hook (or an event, or a response).

Everything here is offline and secret-free by construction.
"""

from __future__ import annotations

import inspect
import re
from collections.abc import Callable
from dataclasses import dataclass
from functools import partial
from pathlib import Path
from typing import Any

import yaml

from .sanitize import sanitize

DEFAULT_HOOKS_PATH: Path = Path.home() / ".config" / "muse-cli-bridge" / "hooks.yaml"

HOOK_PHASES: tuple[str, ...] = ("pre_tool", "post_tool", "on_event")

_SAFE_NAME = re.compile(r"[a-z][a-z0-9_]*\Z")

# Handler signature: arguments object in, any (usually awaited) result out.
Handler = Callable[[dict[str, Any]], Any]
Dispatch = Callable[[str, dict[str, Any]], Any]


def _schema(properties: dict[str, Any], required: list[str] | None = None) -> dict[str, Any]:
    schema: dict[str, Any] = {"type": "object", "properties": properties}
    if required:
        schema["required"] = required
    return schema


# The canonical 16-tool surface. Metadata lives here (not in the adapter) so
# both the MCP adapter and the CLI read the same definitions. Handlers are
# bound by :func:`build_tool_registry` to a backend ``dispatch(name, args)``.
MCP_TOOL_SPECS: tuple[dict[str, Any], ...] = (
    {
        "name": "muse_status",
        "description": "Report the health status of every configured engine (names and statuses only, never secrets).",
        "input_schema": _schema({}),
    },
    {
        "name": "muse_chat",
        "description": "Send a message to Muse and return the assistant's text answer.",
        "input_schema": _schema(
            {
                "message": {"type": "string", "description": "The user message to send."},
                "engine": {"type": "string", "description": "Optional engine name to force."},
                "model": {"type": "string", "description": "Optional model id."},
                "workspace": {"type": "string", "description": "Optional workspace directory."},
            },
            ["message"],
        ),
    },
    {
        "name": "muse_new_chat",
        "description": "Reset conversational context and start a fresh chat session.",
        "input_schema": _schema({}),
    },
    {
        "name": "muse_read_last",
        "description": "Return the most recent personal-agent chat session summary.",
        "input_schema": _schema({}),
    },
    {
        "name": "muse_goals",
        "description": "List the user's personal-agent goals.",
        "input_schema": _schema({}),
    },
    {
        "name": "muse_ideas",
        "description": "List the user's personal-agent idea cards.",
        "input_schema": _schema({}),
    },
    {
        "name": "muse_feed",
        "description": "List the user's personal-agent feed.",
        "input_schema": _schema({}),
    },
    {
        "name": "muse_generate_image",
        "description": "Generate an image from a text prompt using the CDP engine.",
        "input_schema": _schema(
            {"prompt": {"type": "string", "description": "The image prompt."}}, ["prompt"]
        ),
    },
    {
        "name": "muse_generate_video",
        "description": "Generate a video from a text prompt using the CDP engine.",
        "input_schema": _schema(
            {"prompt": {"type": "string", "description": "The video prompt."}}, ["prompt"]
        ),
    },
    {
        "name": "muse_doctor",
        "description": "Diagnose engine health and credential presence/permissions without revealing any secret values.",
        "input_schema": _schema({}),
    },
    {
        "name": "muse_plan",
        "description": "Create an actionable plan for a prompt using the configured workflow engine.",
        "input_schema": _schema(
            {"prompt": {"type": "string", "description": "What to plan."}}, ["prompt"]
        ),
    },
    {
        "name": "muse_grill",
        "description": "Stress-test a plan for gaps, assumptions and missing rollback.",
        "input_schema": _schema(
            {"plan_text": {"type": "string", "description": "The plan to review."}},
            ["plan_text"],
        ),
    },
    {
        "name": "muse_goal",
        "description": "Turn a short goal title into a concrete, measurable goal.",
        "input_schema": _schema(
            {"title": {"type": "string", "description": "The goal title."}}, ["title"]
        ),
    },
    {
        "name": "muse_replay",
        "description": "Replay secret-free workflow events from the event log in sequence order.",
        "input_schema": _schema(
            {
                "after_seq": {
                    "type": "integer",
                    "description": "Return only events with a higher sequence number.",
                },
                "session": {"type": "string", "description": "Optional session filter."},
            }
        ),
    },
    {
        "name": "muse_approve",
        "description": "Approve or deny a pending mutating action by its approval id.",
        "input_schema": _schema(
            {
                "approval_id": {"type": "string", "description": "The pending approval id."},
                "decision": {"type": "string", "description": "approve/allow or deny/reject."},
            },
            ["approval_id", "decision"],
        ),
    },
    {
        "name": "muse_raw",
        "description": (
            "Call an allowlisted gateway method through the bridge. Mutating calls "
            "use the bridge's approval gate: retry with the returned approval_id."
        ),
        "input_schema": _schema(
            {
                "method": {"type": "string", "description": "Gateway method (e.g. chat.history)."},
                "body": {"type": "object", "description": "Request body object."},
                "params": {"type": "object", "description": "Additional CLI params."},
                "timeout": {"type": "number", "description": "Timeout in seconds."},
                "approval_id": {
                    "type": "string",
                    "description": "Approval id from a prior pending response.",
                },
            },
            ["method"],
        ),
    },
)

TOOL_NAMES: tuple[str, ...] = tuple(spec["name"] for spec in MCP_TOOL_SPECS)


@dataclass(frozen=True)
class Tool:
    """One callable tool: metadata plus an async-friendly handler."""

    name: str
    description: str
    input_schema: dict[str, Any]
    handler: Handler

    def __post_init__(self) -> None:
        if not isinstance(self.name, str) or not _SAFE_NAME.match(self.name):
            raise ValueError("invalid tool name")
        if not isinstance(self.description, str) or not self.description:
            raise ValueError("invalid tool description")
        if not isinstance(self.input_schema, dict) or self.input_schema.get("type") != "object":
            raise ValueError("invalid tool schema")
        if not callable(self.handler):
            raise ValueError("invalid tool handler")

    def to_mcp(self) -> dict[str, Any]:
        """The MCP ``tools/list`` shape (camelCase key, no handler)."""
        return {
            "name": self.name,
            "description": self.description,
            "inputSchema": self.input_schema,
        }


class Hooks:
    """Best-effort hook loader and dispatcher.

    ``hooks.yaml`` selects which *named* hooks are enabled per phase; callables
    are bound with :meth:`register`. A broken config, unknown name or failing
    hook is skipped so a user extension can never break the bridge or leak a
    value through an exception message.
    """

    def __init__(
        self,
        path: Path | None = None,
        *,
        config: dict[str, Any] | None = None,
    ) -> None:
        self.path = Path(path) if path is not None else DEFAULT_HOOKS_PATH
        self._config: dict[str, list[str]] = {phase: [] for phase in HOOK_PHASES}
        self._handlers: dict[str, Callable[..., Any]] = {}
        self._configure(config if config is not None else self._load_config())

    def _load_config(self) -> dict[str, Any]:
        """Read YAML with no exceptions escaping; anything odd means 'no hooks'."""
        try:
            raw = yaml.safe_load(self.path.read_text(encoding="utf-8"))
        except (OSError, UnicodeError, yaml.YAMLError, ValueError):
            return {}
        return raw if isinstance(raw, dict) else {}

    def _configure(self, config: dict[str, Any]) -> None:
        for phase in HOOK_PHASES:
            value = config.get(phase)
            if isinstance(value, str):
                value = [value]
            if not isinstance(value, (list, tuple)):
                continue
            self._config[phase] = [
                item for item in value if isinstance(item, str) and item
            ]

    def register(self, phase: str, name: str, fn: Callable[..., Any]) -> None:
        """Bind a callable to a ``(phase, name)`` pair from hooks.yaml."""
        if phase not in HOOK_PHASES:
            raise ValueError("invalid hook phase")
        if not isinstance(name, str) or not name:
            raise ValueError("invalid hook name")
        if not callable(fn):
            raise ValueError("invalid hook handler")
        self._handlers[f"{phase}:{name}"] = fn

    def names(self, phase: str) -> list[str]:
        """Configured hook names for a phase (empty when unknown/broken)."""
        return list(self._config.get(phase, []))

    async def run(self, phase: str, **context: Any) -> None:
        """Run a phase's configured hooks in order, swallowing their failures."""
        for name in self.names(phase):
            fn = self._handlers.get(f"{phase}:{name}")
            if fn is None:
                continue
            try:
                result = fn(**context)
                if inspect.isawaitable(result):
                    await result
            except Exception:  # noqa: BLE001 - a hook never breaks its caller
                continue
        # Best effort: unknown registered hooks are simply never called.

    async def emit(self, kind: str, payload: dict[str, Any] | None = None) -> None:
        """Fire ``on_event`` hooks with a sanitised, content-free context."""
        safe = sanitize(payload if isinstance(payload, dict) else {})
        await self.run("on_event", kind=kind, payload=safe)


class ToolRegistry:
    """Named tool collection that applies hooks around every call."""

    def __init__(self, *, hooks: Hooks | None = None) -> None:
        self.hooks = hooks if hooks is not None else Hooks()
        self._tools: dict[str, Tool] = {}

    def register(self, tool: Tool) -> None:
        if not isinstance(tool, Tool):
            raise ValueError("invalid tool")
        if tool.name in self._tools:
            raise ValueError("duplicate tool")
        self._tools[tool.name] = tool

    def list(self) -> list[Tool]:
        """Tools in registration order (deterministic for MCP and CLI)."""
        return list(self._tools.values())

    def names(self) -> list[str]:
        return list(self._tools)

    async def call(self, name: str, arguments: dict[str, Any] | None = None) -> Any:
        """Dispatch one tool call with pre -> handler -> post -> on_event order."""
        tool = self._tools.get(name) if isinstance(name, str) else None
        if tool is None:
            raise KeyError(name)
        args = arguments if isinstance(arguments, dict) else {}
        safe_args = sanitize(args)  # hooks never see a secret-bearing mapping key
        await self.hooks.run("pre_tool", tool=tool.name, arguments=safe_args)
        try:
            result = tool.handler(args)
            if inspect.isawaitable(result):
                result = await result
        finally:
            await self.hooks.run("post_tool", tool=tool.name, arguments=safe_args)
        await self.hooks.emit("tool.called", {"tool": tool.name})
        return result


def build_tool_registry(dispatch: Dispatch, *, hooks: Hooks | None = None) -> ToolRegistry:
    """Build the canonical 16-tool registry bound to ``dispatch(name, args)``."""
    registry = ToolRegistry(hooks=hooks)
    for spec in MCP_TOOL_SPECS:
        registry.register(
            Tool(
                name=spec["name"],
                description=spec["description"],
                input_schema=spec["input_schema"],
                handler=partial(dispatch, spec["name"]),
            )
        )
    return registry


__all__ = [
    "DEFAULT_HOOKS_PATH",
    "HOOK_PHASES",
    "MCP_TOOL_SPECS",
    "TOOL_NAMES",
    "Dispatch",
    "Handler",
    "Hooks",
    "Tool",
    "ToolRegistry",
    "build_tool_registry",
]
