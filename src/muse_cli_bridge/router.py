"""Capability router and policy for :mod:`muse_cli_bridge`.

Decision order (see the design spec, section 3.5):

1. explicit ``req.engine`` (``--engine`` / MCP ``engine`` argument),
2. media capability intent (``image`` / ``video`` / ``multi_account``) -> CDP,
3. personal-agent intent (``goal`` / ``idea`` / ``feed`` / ``minha sessão`` /
   ``what did I ask muse``) -> Noise,
4. code default -> official CLI,
5. at stream time: fall back to the next ``health.ok`` engine, preserving the
   ``text_delta`` chunks already emitted.

A YAML policy at ``~/.config/muse-cli-bridge/routes.yaml`` may reorder the
rules and/or the engine preference list, but it can never override an explicit
engine selection. Policy parsing is best-effort: a missing or malformed file
silently falls back to the built-in order, and no file content is ever logged.

:meth:`Router.stream` is deliberately an **async generator function** (not a
coroutine returning a generator). The HTTP server only owns the ``stream(req)``
hook, so this generator closes every engine it touches in its own ``finally``;
that is what carries an SSE-disconnect cancellation down to the subprocess.
No credential value, path or upstream exception text is ever placed in an
error message raised here.
"""

from __future__ import annotations

import unicodedata
from collections.abc import AsyncIterator
from dataclasses import dataclass
from pathlib import Path
from typing import Any

from .errors import BridgeError, MissingAuth
from .models import ChatRequest, Chunk, Engine

_DEFAULT_POLICY_PATH = Path.home() / ".config" / "muse-cli-bridge" / "routes.yaml"

_DEFAULT_RULES: tuple[str, ...] = ("explicit", "capability", "personal", "code")
_KNOWN_RULES = frozenset(_DEFAULT_RULES)

# Media capability intent -> the capability the request needs. The three names
# are also the exact capability strings advertised by the CDP engine.
_MEDIA_TOKENS: tuple[tuple[str, tuple[str, ...]], ...] = (
    ("image", ("image", "imagem", "foto", "photo", "picture", "gerar imagem")),
    ("video", ("video", "clip", "gerar video")),
    (
        "multi_account",
        (
            "multi account",
            "multi-account",
            "multiaccount",
            "multiple accounts",
            "varias contas",
        ),
    ),
)

_PERSONAL_TOKENS: tuple[str, ...] = (
    "goal",
    "idea",
    "feed",
    "minha sessao",
    "minhas sessoes",
    "what did i ask muse",
)
_PERSONAL_CAPS = frozenset({"goals", "ideas", "feed", "sessions"})

_FIXED_AUTH_MESSAGE = "engine unavailable: authentication required"
_ALL_FAILED_MESSAGE = "all engines failed"
_NO_ENGINES_MESSAGE = "no engines configured"


@dataclass(frozen=True)
class _Policy:
    """Validated subset of routes.yaml that the router actually consumes."""

    rules: tuple[str, ...] = _DEFAULT_RULES
    engines: tuple[str, ...] = ()


def _normalize(text: str) -> str:
    """Fold accents and case so Portuguese and English intents match tokens."""
    folded = unicodedata.normalize("NFKD", text).encode("ascii", "ignore").decode("ascii")
    return " ".join(folded.lower().split())


def _request_text(req: ChatRequest) -> str:
    """Flatten message text parts into one normalized string."""
    parts: list[str] = []
    for message in req.messages:
        if not isinstance(message, dict):
            continue
        content = message.get("content", "")
        if isinstance(content, str):
            parts.append(content)
        elif isinstance(content, list):
            for part in content:
                if isinstance(part, str):
                    parts.append(part)
                elif isinstance(part, dict) and isinstance(part.get("text"), str):
                    parts.append(part["text"])
    return _normalize(" ".join(parts))


def _media_capability(text: str) -> str | None:
    for capability, tokens in _MEDIA_TOKENS:
        if any(token in text for token in tokens):
            return capability
    return None


def _has_personal_intent(text: str) -> bool:
    return any(token in text for token in _PERSONAL_TOKENS)


def _names(value: Any) -> tuple[str, ...]:
    """Accept a YAML list or a comma-separated string of plain names."""
    if isinstance(value, str):
        return tuple(part.strip() for part in value.split(",") if part.strip())
    if isinstance(value, (list, tuple)):
        return tuple(
            str(item).strip()
            for item in value
            if isinstance(item, str) and str(item).strip()
        )
    return ()


def _with_fallback(
    matches: list[Engine], ordered: list[Engine], rule: str
) -> list[tuple[Engine, str, bool]]:
    """Put the rule's matches first, then every other engine as fallback."""
    selected = list(matches)
    chosen = {id(engine) for engine in selected}
    selected.extend(engine for engine in ordered if id(engine) not in chosen)
    return [(engine, rule, False) for engine in selected]


def _load_policy(path: Path | None, engine_names: tuple[str, ...]) -> _Policy:
    """Read routes.yaml if present; ignore anything we cannot safely use."""
    try:
        target = _DEFAULT_POLICY_PATH if path is None else Path(path)
        raw = target.read_text(encoding="utf-8")
    except (OSError, ValueError, TypeError):
        return _Policy()
    try:
        import yaml

        data = yaml.safe_load(raw)
    except Exception:  # noqa: BLE001 - a broken policy must not break the bridge
        return _Policy()
    if not isinstance(data, dict):
        return _Policy()

    raw_rules = _names(data.get("rules"))
    raw_order = _names(data.get("order"))
    raw_engines = _names(data.get("engines")) or _names(data.get("preference"))
    # `order` is the documented key; accept rule names or engine names in it.
    if raw_order and all(name in _KNOWN_RULES for name in raw_order):
        raw_rules = raw_rules or raw_order
    elif raw_order:
        raw_engines = raw_engines or raw_order

    # Explicit is always evaluated first: a policy can never override --engine.
    rules: list[str] = ["explicit"]
    rules.extend(name for name in raw_rules if name in _KNOWN_RULES and name != "explicit")
    rules.extend(name for name in _DEFAULT_RULES if name not in rules)

    engines = tuple(dict.fromkeys(name for name in raw_engines if name in engine_names))
    return _Policy(rules=tuple(rules), engines=engines)


async def _health_status(engine: Engine) -> str:
    """Probe health without ever surfacing exception text (it may hold secrets)."""
    try:
        return (await engine.health()).status
    except Exception:  # noqa: BLE001
        return "unavailable"


async def _aclose_quietly(iterator: Any) -> None:
    aclose = getattr(iterator, "aclose", None)
    if not callable(aclose):
        return
    try:
        await aclose()
    except Exception:  # noqa: BLE001 - never mask the original failure
        pass


async def _close_engine(engine: Engine) -> None:
    try:
        await engine.close()
    except Exception:  # noqa: BLE001 - never mask the original failure
        pass


class Router:
    """Choose an engine per capability/intent and stream with fallback."""

    def __init__(self, engines: dict[str, Engine], policy_path: Path | None = None) -> None:
        self.engines: dict[str, Engine] = dict(engines)
        self._policy = _load_policy(policy_path, tuple(self.engines))

    # -- decision surface ------------------------------------------------------

    def _ranked(self, req: ChatRequest) -> list[tuple[Engine, str, bool]]:
        """Return ``(engine, rule, fixed)`` candidates, primary first.

        The tail of the list is the fallback chain; ``fixed=True`` marks an
        explicit engine selection, which is the only single-element chain.
        """
        if not self.engines:
            return []

        preference = self._policy.engines or tuple(self.engines)
        ordered = [self.engines[name] for name in preference if name in self.engines]
        known = set(preference)
        ordered.extend(engine for name, engine in self.engines.items() if name not in known)

        text = _request_text(req)
        for rule in self._policy.rules:
            if rule == "explicit":
                if req.engine is None:
                    continue
                engine = self.engines.get(req.engine)
                if engine is None:
                    raise MissingAuth("requested engine is not configured", status_code=503)
                return [(engine, "explicit-engine", True)]

            if rule == "capability":
                capability = _media_capability(text)
                if capability is None:
                    continue
                matches = [
                    engine for engine in ordered if capability in engine.capabilities()
                ]
                if matches:
                    return _with_fallback(matches, ordered, f"capability-{capability}")
                continue

            if rule == "personal":
                if not _has_personal_intent(text):
                    continue
                matches = [
                    engine
                    for engine in ordered
                    if _PERSONAL_CAPS & set(engine.capabilities())
                ]
                if matches:
                    return _with_fallback(matches, ordered, "intent-personal-agent")
                continue

            if rule == "code":
                matches = [engine for engine in ordered if "code" in engine.capabilities()]
                if not matches:
                    matches = ordered
                if matches:
                    return _with_fallback(matches, ordered, "default-code")

        return _with_fallback(ordered, ordered, "default-code")

    def choose(self, req: ChatRequest) -> tuple[Engine, str]:
        """Return the primary engine and the human-readable rule that picked it."""
        if not self.engines:
            raise BridgeError(_NO_ENGINES_MESSAGE, status_code=502)
        engine, rule, _fixed = self._ranked(req)[0]
        return engine, rule

    def explain(self, req: ChatRequest) -> str:
        """Return ``"<engine>: <rule>"`` for ``route --explain``."""
        engine, rule = self.choose(req)
        return f"{engine.name}: {rule}"

    # -- streaming surface -----------------------------------------------------

    async def stream(self, req: ChatRequest) -> AsyncIterator[Chunk]:
        """Stream the chosen engine, falling back on transient failure.

        This is an async generator function on purpose: ``agen.aclose()`` (the
        server's SSE-disconnect path) runs the ``finally`` below, which closes
        any in-flight child generator and every engine this call used.
        """
        candidates = self._ranked(req)
        if not candidates:
            raise BridgeError(_NO_ENGINES_MESSAGE, status_code=502)

        used: set[int] = set()
        closed: set[int] = set()
        inner: AsyncIterator[Chunk] | None = None
        try:
            for index, (engine, _rule, fixed) in enumerate(candidates):
                if (await _health_status(engine)) != "ok":
                    if fixed:
                        raise MissingAuth(_FIXED_AUTH_MESSAGE, status_code=503)
                    continue

                if index > 0:
                    # The chosen engine was skipped/failed: mark the switch so
                    # clients can tell the stream came from a different engine.
                    yield Chunk(kind="text_delta", text="", data={"fallback": True})

                try:
                    inner = engine.chat(req)
                    used.add(id(engine))
                    async for chunk in inner:
                        yield chunk
                    inner = None
                    return
                except Exception:  # noqa: BLE001 - transient engine failure -> fallback
                    await _aclose_quietly(inner)
                    inner = None
                    used.discard(id(engine))
                    await _close_engine(engine)
                    closed.add(id(engine))
                    if fixed:
                        raise
                    continue

            raise BridgeError(_ALL_FAILED_MESSAGE, status_code=502)
        finally:
            await _aclose_quietly(inner)
            for engine in self.engines.values():
                if id(engine) in used and id(engine) not in closed:
                    await _close_engine(engine)


__all__ = ["Router"]
