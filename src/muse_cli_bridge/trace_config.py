"""Operator-controlled trace mode for the pro TUI.

Trace mode subscribes to the gateway's live event stream and mirrors every
safe field into the TUI, plus the local device audit events. It is off by
default and can only be enabled by this machine's operator through the CLI,
the persisted 0600 config, or an explicit environment variable. No remote
invoke can change it.
"""

from __future__ import annotations

import json
import os
import stat
from pathlib import Path
from typing import Any

from .device.tools import _write_private_json

TRACE_ENV = "MUSE_TRACE"
DEFAULT_TRACE_CONFIG: dict[str, Any] = {"enabled": False}


def trace_config_path() -> Path:
    """Resolve at call time so tests can redirect HOME."""
    return Path(os.path.expanduser("~")) / ".config" / "muse-cli-bridge" / "trace.json"


def trace_enabled() -> bool:
    """Return True only for an explicit, valid, private opt-in."""
    raw = os.environ.get(TRACE_ENV)
    if raw is not None:
        return raw.strip().lower() in {"1", "true", "yes", "on"}
    path = trace_config_path()
    try:
        info = path.lstat()
    except OSError:
        return False
    if (
        not stat.S_ISREG(info.st_mode)
        or info.st_mode & 0o077
        or info.st_size > 4096
    ):
        return False
    try:
        data = json.loads(path.read_text(encoding="utf-8"))
    except (OSError, UnicodeError, ValueError):
        return False
    return isinstance(data, dict) and data.get("enabled") is True


def set_trace_enabled(enabled: bool) -> dict[str, Any]:
    """Persist the operator's choice with private permissions."""
    if not isinstance(enabled, bool):
        raise ValueError("invalid_trace_value")
    _write_private_json(trace_config_path(), {"enabled": enabled})
    return {"enabled": enabled, "config": str(trace_config_path())}


__all__ = ["TRACE_ENV", "trace_config_path", "trace_enabled", "set_trace_enabled"]
