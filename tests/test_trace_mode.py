"""Offline tests for operator-controlled full event tracing."""

from __future__ import annotations

import json
from pathlib import Path

from muse_cli_bridge import trace_config
from muse_cli_bridge.engines.noise import _trace_record


def test_trace_config_is_private_explicit_and_fails_closed(tmp_path: Path, monkeypatch) -> None:
    monkeypatch.setenv("HOME", str(tmp_path))
    monkeypatch.delenv(trace_config.TRACE_ENV, raising=False)
    assert trace_config.trace_enabled() is False

    result = trace_config.set_trace_enabled(True)
    assert result["enabled"] is True
    path = Path(result["config"])
    assert path.stat().st_mode & 0o777 == 0o600
    assert trace_config.trace_enabled() is True

    path.chmod(0o644)
    assert trace_config.trace_enabled() is False
    path.chmod(0o600)
    path.write_text("not json", encoding="utf-8")
    assert trace_config.trace_enabled() is False

    monkeypatch.setenv(trace_config.TRACE_ENV, "1")
    assert trace_config.trace_enabled() is True


def test_trace_record_projects_only_safe_short_fields() -> None:
    row = _trace_record({
        "event": "agent.status",
        "seq": 12,
        "payload": {
            "activity_text": "is working",
            "status": "running",
            "access_token": "SECRET_TOKEN",
            "url": "wss://vm/?auth_token=SECRET_TOKEN",
            "details": {"items": [{"query": "cafe", "tool": "browser_search", "secret": "x"}]},
        },
    })
    assert row["event"] == "agent.status"
    assert row["activity_text"] == "is working"
    assert row["items"] == [{"query": "cafe", "tool": "browser_search"}]
    assert "SECRET_TOKEN" not in json.dumps(row)
    assert "access_token" not in row
    assert "url" not in row
