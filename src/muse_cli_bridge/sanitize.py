"""One shared secret filter for bridge frames and event payloads.

Both :mod:`muse_cli_bridge.tui_bridge` and :mod:`muse_cli_bridge.workflow`
use :func:`sanitize`. A key is dropped when it is credential-bearing as a
whole (``api_key``, ``X-API-Key``, ``key``) or when one of its camel-case /
separator-delimited components is (``mySecretValue``, ``access_token``).
Whole components avoid over-blocking benign names such as ``monkey``,
``keyboard`` and ``tokenize``. String *values* are passed through the same
free-text redactor as approval details, so a token embedded in a message
cannot ride along in a frame or an event. Traversal is cycle- and
depth-bounded: hostile payloads must never raise ``RecursionError``.
"""

from __future__ import annotations

import re
from typing import Any

# Exact, case-insensitive key names that are always credential-bearing.
_SECRET_EXACT = frozenset({
    "key", "api_key", "apikey", "x-api-key",
    "cookie", "token", "secret", "password", "passwd", "pwd",
    "authorization", "auth", "credential", "credentials", "bearer", "private",
    "access_token", "refresh_token", "stderr", "stdout",
    "jwt", "passphrase", "session_key", "client_secret",
})

# A single component from a split key that is enough to mark it secret.
_SECRET_PART = frozenset({
    "key", "apikey", "secret", "token", "cookie", "password", "passwd", "pwd",
    "authorization", "auth", "credential", "credentials", "bearer", "private",
    "stderr", "stdout", "jwt", "passphrase",
})

# Traversal guards for untrusted, possibly self-referential structures.
_MAX_SANITIZE_DEPTH = 32
_MAX_STRING_VALUE = 64 * 1024
_CYCLE_MARKER = "[cycle]"
_DEPTH_MARKER = "[truncated]"

_CAMEL_BOUNDARY = re.compile(r"(?<=[a-z0-9])(?=[A-Z])")
_SPLIT = re.compile(r"[^A-Za-z0-9]+")

# Free-text redaction for approval details. A command line can carry a token in
# `key=value`, `Bearer ...`, a URL's userinfo or a recognisable credential
# prefix; none of those may reach an approval prompt or a durable approval file.
_SECRET_WORDS = (
    "authorization",
    "api[_-]?key",
    "apikey",
    "access[_-]?token",
    "refresh[_-]?token",
    "token",
    "secret",
    "password",
    "passwd",
    "pwd",
    "passphrase",
    "cookie",
    "credential",
    "jwt",
)
# Quoted values may contain spaces; consume the whole quoted fragment first so
# an unquoted pattern cannot strip only its first word and leave the rest.
_QUOTED_ASSIGNMENT = re.compile(
    r"(?i)\b(" + "|".join(_SECRET_WORDS) + r")\b\s*[:=]\s*([\"'])(.*?)\2"
)
_ASSIGNMENT = re.compile(
    r"(?i)\b(" + "|".join(_SECRET_WORDS) + r")\b(\s*[:=]\s*|[\s]+)([\"']?)([^\s\"',;]+)"
)
_BEARER = re.compile(r"(?i)\b(bearer)\s+([A-Za-z0-9._~+/=-]+)")
_URL_USERINFO = re.compile(r"(?i)\b([a-z][a-z0-9+.-]*://)([^/@\s]+)@")
_CREDENTIAL_PREFIX = re.compile(
    r"\b(?:sk|mgst|glpat|gh[pousr]|xox[baprs]|AKIA|ASIA)[-_][A-Za-z0-9_-]{12,}\b"
)
_AWS_KEY = re.compile(r"\b(?:AKIA|ASIA)[0-9A-Z]{16}\b")
_JWT = re.compile(
    r"\beyJ[A-Za-z0-9_-]{8,}\.eyJ[A-Za-z0-9_-]{8,}\.[A-Za-z0-9_-]{8,}\b"
)
_HEX_TOKEN = re.compile(r"\b[A-Fa-f0-9]{32,}\b")


def is_secret_key(key: Any) -> bool:
    """True when a mapping key must never reach a frame or the event log."""
    if not isinstance(key, str):
        return True
    normalized = key.lower()
    if normalized in _SECRET_EXACT:
        return True
    parts = [part.lower() for part in _SPLIT.split(_CAMEL_BOUNDARY.sub("_", key)) if part]
    return any(part in _SECRET_PART for part in parts)


def sanitize(value: Any) -> Any:
    """Recursively strip secret-like keys and redact secret-looking strings.

    Cycles are replaced by a fixed marker and traversal is depth-bounded, so a
    hostile payload can neither hang the bridge nor smuggle a credential
    through a ``RecursionError``. Shared (non-cyclic) references are preserved.
    """

    def walk(item: Any, active: set[int], depth: int) -> Any:
        if depth > _MAX_SANITIZE_DEPTH:
            return _DEPTH_MARKER
        if isinstance(item, dict):
            marker = id(item)
            if marker in active:
                return _CYCLE_MARKER
            active.add(marker)
            try:
                return {
                    key: walk(child, active, depth + 1)
                    for key, child in item.items()
                    if not is_secret_key(key)
                }
            finally:
                active.discard(marker)
        if isinstance(item, (list, tuple)):
            marker = id(item)
            if marker in active:
                return _CYCLE_MARKER
            active.add(marker)
            try:
                return [walk(child, active, depth + 1) for child in item]
            finally:
                active.discard(marker)
        if isinstance(item, str):
            return redact_text(item, limit=_MAX_STRING_VALUE)
        return item

    return walk(value, set(), 0)


def redact_text(value: str, *, limit: int = 4000) -> str:
    """Scrub credential-looking fragments from user-visible free text.

    This is deliberately conservative: it removes the common ways a token or
    cookie appears on a command line while leaving the actual command and path
    readable, so an approver can still see what will run. Bearer and quoted
    assignments are handled before generic ``key=value`` matching: otherwise
    ``Authorization: Bearer abc`` would drop only the word ``Bearer`` and
    leave the token itself in the clear.
    """
    if not isinstance(value, str):
        return ""
    text = _QUOTED_ASSIGNMENT.sub(
        lambda m: f"{m.group(1)}={m.group(2)}[redacted]{m.group(2)}", value
    )
    text = _BEARER.sub(r"\1 [redacted]", text)
    text = _ASSIGNMENT.sub(lambda m: f"{m.group(1)}{m.group(2)}{m.group(3)}[redacted]", text)
    text = _URL_USERINFO.sub(r"\1[redacted]@", text)
    text = _CREDENTIAL_PREFIX.sub("[redacted]", text)
    text = _AWS_KEY.sub("[redacted]", text)
    text = _JWT.sub("[redacted]", text)
    text = _HEX_TOKEN.sub("[redacted]", text)
    return text[:limit]


__all__ = ["is_secret_key", "redact_text", "sanitize"]
