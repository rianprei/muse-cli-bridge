"""Core value types shared by every engine, adapter and router."""

from __future__ import annotations

from collections.abc import AsyncIterator
from dataclasses import dataclass, field
from typing import Any, Literal, Protocol


@dataclass(frozen=True)
class Chunk:
    """One item of a streamed chat response (a discriminated union by ``kind``)."""

    kind: Literal["text_delta", "tool_call", "usage", "activity", "final", "error"]
    text: str = ""
    data: dict[str, Any] = field(default_factory=dict)


@dataclass(frozen=True)
class ChatRequest:
    """Engine-agnostic chat request."""

    messages: list[dict[str, Any]]
    model: str | None = None
    stream: bool = True
    tools: list[dict[str, Any]] | None = None
    engine: str | None = None
    workspace: str | None = None
    # TUI ``open`` selection. Engines that support conversations (Noise) pass it
    # to the gateway; others ignore it. Optional so every existing caller keeps
    # its exact behaviour.
    session_id: str | None = None
    # Local path *references* from the composer. No file contents are read or
    # uploaded by the bridge; engines may include them as prompt context.
    attachments: tuple[str, ...] = ()


@dataclass(frozen=True)
class Health:
    """Result of an engine health probe. No secrets, ever."""

    status: Literal["ok", "missing_auth", "unavailable", "degraded"]
    detail: str = ""


class Engine(Protocol):
    """Interface every upstream engine implements."""

    name: str

    def capabilities(self) -> frozenset[str]: ...

    async def health(self) -> Health: ...

    def chat(self, req: ChatRequest) -> AsyncIterator[Chunk]: ...

    async def close(self) -> None: ...
