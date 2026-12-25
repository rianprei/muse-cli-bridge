"""Parser for the MSP JSONL stream emitted by ``muse exec --json``.

Only the three payload types that carry response data are translated into
``Chunk`` objects. Lifecycle, task, reconciliation and other events are
intentionally ignored, as are malformed lines.
"""

from __future__ import annotations

import json
from typing import Any

from ..models import Chunk

_DELTA = "run.output.delta"
_FINAL = "run.terminal.completed"
_USAGE = "run.usage"


def parse_event(line: str) -> Chunk | None:
    """Translate one MSP JSONL line into a ``Chunk``, or ``None`` if irrelevant.

    The parser is total: malformed JSON, non-object records and unexpected
    payload shapes are all ignored instead of raising.
    """
    try:
        event: Any = json.loads(line)
    except (TypeError, ValueError):
        return None

    if not isinstance(event, dict):
        return None

    payload_type = event.get("payload_type")
    if payload_type not in (_DELTA, _FINAL, _USAGE):
        return None

    payload = event.get("payload")
    if not isinstance(payload, dict):
        return None

    if payload_type == _USAGE:
        return Chunk(kind="usage", data=payload)

    text = payload.get("text")
    if not isinstance(text, str):
        return None

    kind = "text_delta" if payload_type == _DELTA else "final"
    return Chunk(kind=kind, text=text)
