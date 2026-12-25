"""Tests for the local automation store (Task 6).

All state lives in tmp_path; the injected event log is the audit sink. No
secret value from an automation command ever reaches a response or an event.
"""

from __future__ import annotations

import asyncio
import json

import pytest
from muse_cli_bridge.automations import AutomationStore
from muse_cli_bridge.tools import Hooks
from muse_cli_bridge.workflow import EventLog


def _mode(path) -> str:
    return oct(path.stat().st_mode & 0o777)


# --- persistence ---------------------------------------------------------------


def test_add_list_and_persistence_are_secret_free_and_0600(tmp_path):
    path = tmp_path / "automations.jsonl"
    store = AutomationStore(path)
    record = store.add(
        "nightly", "echo hello --api-key=SECRET_A", due_at=1.0, interval=60.0
    )

    assert record["name"] == "nightly"
    assert "command" not in record  # raw command is never returned
    assert "SECRET_A" not in json.dumps(record)

    items = store.list()
    assert len(items) == 1
    assert "command" not in items[0]
    assert "SECRET_A" not in json.dumps(items)
    assert _mode(path) == "0o600"

    # A fresh store sees the same records (JSONL persistence).
    assert AutomationStore(path).list() == items


@pytest.mark.parametrize("name", ["", "bad name", "../escape", "UPPER"])
def test_add_rejects_bad_names(tmp_path, name):
    store = AutomationStore(tmp_path / "a.jsonl")
    with pytest.raises(ValueError):
        store.add(name, "echo hi")


def test_add_rejects_empty_command(tmp_path):
    store = AutomationStore(tmp_path / "a.jsonl")
    with pytest.raises(ValueError):
        store.add("ok", "")


# --- run_due auditing ----------------------------------------------------------


def test_run_due_audits_secret_free_events(tmp_path):
    path = tmp_path / "automations.jsonl"
    log = EventLog(tmp_path / "events.jsonl")
    store = AutomationStore(path, event_log=log)
    secret = "SECRET_RUN_9f3a"
    store.add("deploy", f"muse-cli raw x --token={secret}", due_at=100.0, interval=0)

    ran = asyncio.run(store.run_due(now=200.0))
    assert len(ran) == 1
    assert ran[0]["name"] == "deploy"
    assert secret not in json.dumps(ran)

    events = log.replay()
    kinds = [event["kind"] for event in events]
    assert "automation.started" in kinds
    assert "automation.completed" in kinds
    payload = json.dumps(events)
    assert secret not in payload
    assert "token" not in payload

    # One-shot automation is disabled after running and stays 0600.
    assert store.list()[0]["enabled"] is False
    assert _mode(path) == "0o600"
    assert _mode(tmp_path / "events.jsonl") == "0o600"


def test_run_due_advances_interval_and_skips_future(tmp_path):
    store = AutomationStore(tmp_path / "a.jsonl")
    store.add("periodic", "echo hi", due_at=10.0, interval=5.0)
    store.add("future", "echo hi", due_at=1000.0, interval=5.0)

    ran = asyncio.run(store.run_due(now=12.0))
    assert [item["name"] for item in ran] == ["periodic"]

    by_name = {item["name"]: item for item in store.list()}
    assert by_name["periodic"]["due_at"] == 17.0
    assert by_name["future"]["due_at"] == 1000.0


def test_run_due_fires_on_event_hook(tmp_path):
    hooks_path = tmp_path / "hooks.yaml"
    hooks_path.write_text("on_event: [audit]\n", encoding="utf-8")
    hooks = Hooks(hooks_path)
    seen: list[str] = []
    hooks.register("on_event", "audit", lambda **ctx: seen.append(ctx["kind"]))

    store = AutomationStore(tmp_path / "a.jsonl", hooks=hooks)
    store.add("task", "echo hi", due_at=1.0, interval=0)
    asyncio.run(store.run_due(now=2.0))
    assert "automation.completed" in seen
