"""Engine backed by the locally installed ``muse exec`` CLI.

The CLI is driven as a subprocess in ``--json`` mode; its MSP JSONL stdout is
translated into bridge ``Chunk`` objects by :mod:`msp`.
"""

from __future__ import annotations

import asyncio
import shutil
from collections.abc import AsyncIterator
from pathlib import Path
from typing import Any

from ..auth import discover_credentials
from ..models import ChatRequest, Chunk, Health
from .msp import parse_event

# Bounded shutdown: a child that ignores SIGTERM is killed and reaped instead
# of leaving close() (and the request that owns it) waiting forever.
_CLOSE_TIMEOUT = 5
_LOOSE_MODE_DETAIL = "auth.json has loose permissions; chmod 0600 and retry"


class OfficialCliEngine:
    """Run prompts through the official muse CLI and stream its MSP output."""

    name = "official"

    def __init__(
        self,
        muse_bin: str = "muse",
        *,
        provider: str = "meta",
        auth_path: Path | None = None,
    ) -> None:
        self.muse_bin = muse_bin
        self.provider = provider
        self.auth_path = (
            Path(auth_path)
            if auth_path is not None
            else discover_credentials()["official"].path
        )
        self._proc: Any | None = None

    def capabilities(self) -> frozenset[str]:
        return frozenset({"code", "chat"})

    async def health(self) -> Health:
        """Report ``ok`` only with both the CLI and its credential file present."""
        binary = Path(self.muse_bin)
        binary_exists = await asyncio.to_thread(
            lambda: binary.exists() or shutil.which(self.muse_bin) is not None
        )
        if not binary_exists:
            return Health(status="unavailable", detail="muse CLI binary not found")
        if not await asyncio.to_thread(self.auth_path.exists):
            return Health(status="missing_auth", detail="run: muse login")
        # Metadata only: mode_ok comes from stat(), never from file contents.
        if not discover_credentials()["official"].mode_ok:
            return Health(status="degraded", detail=_LOOSE_MODE_DETAIL)
        return Health(status="ok")

    def _argv(self, req: ChatRequest) -> list[str]:
        argv = [self.muse_bin, "exec", "--json", "--provider", self.provider]
        if req.model:
            argv += ["--model", req.model]
        if req.workspace:
            argv += ["--workspace", req.workspace]
        argv.append(self._prompt_from(req))
        return argv

    @staticmethod
    def _prompt_from(req: ChatRequest) -> str:
        """Use the most recent user message as the prompt (text parts only)."""
        for message in reversed(req.messages):
            if not isinstance(message, dict) or message.get("role") != "user":
                continue
            content = message.get("content", "")
            if isinstance(content, str):
                return content
            if isinstance(content, list):
                parts: list[str] = []
                for part in content:
                    if isinstance(part, str):
                        parts.append(part)
                    elif isinstance(part, dict) and isinstance(part.get("text"), str):
                        parts.append(part["text"])
                return "\n".join(parts)
        return ""

    async def chat(self, req: ChatRequest) -> AsyncIterator[Chunk]:
        """Stream parsed MSP chunks; emit one ``error`` chunk on non-zero exit."""
        proc = await asyncio.create_subprocess_exec(
            *self._argv(req),
            stdout=asyncio.subprocess.PIPE,
            stderr=asyncio.subprocess.DEVNULL,
            encoding="utf-8",
        )
        self._proc = proc

        async for raw_line in proc.stdout:
            line = (
                raw_line.decode("utf-8", "replace")
                if isinstance(raw_line, bytes)
                else raw_line
            )
            chunk = parse_event(line)
            if chunk is not None:
                yield chunk

        return_code = await proc.wait()
        if return_code != 0:
            yield Chunk(kind="error", data={"exit_code": int(return_code)})

    async def close(self) -> None:
        """Terminate the most recent child process, if still running."""
        proc = self._proc
        if proc is None:
            return
        self._proc = None
        try:
            proc.terminate()
        except ProcessLookupError:
            pass
        try:
            await asyncio.wait_for(proc.wait(), _CLOSE_TIMEOUT)
        except TimeoutError:
            proc.kill()
            await proc.wait()
