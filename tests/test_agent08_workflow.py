"""Agent 08 audit: approval workflow and sanitizer hardening (fully offline).

Covers the adversarial edges of the shared approval gate: concurrent and
cross-process decisions, grant expiry, unknown ids, oversized inputs,
self-referential payloads, credential patterns and audit-log completeness.
No gateway, home-directory config or subprocess is involved.
"""

from __future__ import annotations

import asyncio
import json
import stat
import time
from concurrent.futures import ThreadPoolExecutor
from pathlib import Path
from typing import Any

import pytest
from muse_cli_bridge import workflow as wf_mod
from muse_cli_bridge.sanitize import is_secret_key, redact_text, sanitize
from muse_cli_bridge.workflow import (
    APPROVAL_TTL_SECONDS,
    MAX_PAYLOAD_BYTES,
    EventLog,
    PayloadTooLarge,
    Workflow,
)


class PlainEngine:
    """Approval tests never chat; the engine is deliberately inert."""

    name = "plain"

    def capabilities(self) -> frozenset[str]:
        return frozenset()

    async def health(self) -> Any:
        return None

    async def close(self) -> None:
        return None


def _workflow(tmp_path: Path, *, durable: bool = False) -> Workflow:
    return Workflow(
        PlainEngine(),
        EventLog(tmp_path / "events.jsonl"),
        approval_path=tmp_path / "approvals.json" if durable else None,
    )


def _kinds(log: EventLog) -> list[str]:
    return [event["kind"] for event in log.replay()]


# -- expiry and stale grants ---------------------------------------------------


@pytest.mark.parametrize("durable", [False, True])
def test_grant_expires_and_cannot_be_replayed(tmp_path: Path, monkeypatch, durable: bool) -> None:
    clock = [time.time()]
    monkeypatch.setattr(wf_mod.time, "time", lambda: clock[0])
    workflow = _workflow(tmp_path, durable=durable)
    approval_id = workflow.request_approval(
        "device.code.write", "write a.txt", fingerprint="digest-abc"
    )
    assert workflow.approval_status(approval_id) == "pending"
    assert workflow.approval_fingerprint(approval_id) == "digest-abc"

    clock[0] += APPROVAL_TTL_SECONDS + 1
    assert workflow.approval_status(approval_id) == "expired"
    assert workflow.approval_fingerprint(approval_id) == ""
    assert workflow.pending_approvals() == []
    result = asyncio.run(workflow.approve(approval_id, "approve"))
    assert result["status"] == "expired"
    # Expiry is audited exactly once; a second attempt cannot duplicate it.
    assert asyncio.run(workflow.approve(approval_id, "deny"))["status"] == "expired"
    kinds = _kinds(workflow.log)
    assert kinds.count("approval.requested") == 1
    assert kinds.count("approval.expired") == 1
    assert "approval.approved" not in kinds and "approval.denied" not in kinds


def test_an_approved_but_expired_grant_stops_authorising(tmp_path: Path, monkeypatch) -> None:
    clock = [time.time()]
    monkeypatch.setattr(wf_mod.time, "time", lambda: clock[0])
    workflow = _workflow(tmp_path, durable=True)
    approval_id = workflow.request_approval("device.system.run", "echo hi", fingerprint="fp")
    assert asyncio.run(workflow.approve(approval_id, "yes"))["status"] == "approved"

    clock[0] += APPROVAL_TTL_SECONDS + 1
    assert workflow.approval_status(approval_id) == "expired"
    assert workflow.approval_fingerprint(approval_id) == ""


def test_undated_or_malformed_expiry_fails_closed(tmp_path: Path) -> None:
    workflow = _workflow(tmp_path, durable=True)
    approval_id = workflow.request_approval("action", "detail", fingerprint="fp")
    path = tmp_path / "approvals.json"
    records = json.loads(path.read_text(encoding="utf-8"))
    records[approval_id].pop("expires_at")
    path.write_text(json.dumps(records), encoding="utf-8")

    assert workflow.approval_status(approval_id) == "expired"
    assert workflow.approval_fingerprint(approval_id) == ""


# -- approve races, unknown ids, idempotence -----------------------------------


async def test_concurrent_decisions_audit_once(tmp_path: Path) -> None:
    for durable in (False, True):
        workflow = _workflow(tmp_path / f"mode-{durable}", durable=durable)
        approval_id = workflow.request_approval("action", "detail")
        results = await asyncio.gather(
            workflow.approve(approval_id, "approve"),
            workflow.approve(approval_id, "deny"),
            workflow.approve(approval_id, "yes"),
        )
        assert {result["status"] for result in results} == {"approved"}
        kinds = _kinds(workflow.log)
        assert kinds.count("approval.requested") == 1
        assert kinds.count("approval.approved") == 1
        assert "approval.denied" not in kinds


def test_shared_inbox_decides_once_across_workflows(tmp_path: Path) -> None:
    """Two workflows = two processes: flock must pick a single winner."""
    log = EventLog(tmp_path / "events.jsonl")
    path = tmp_path / "approvals.json"
    maker = Workflow(PlainEngine(), log, approval_path=path)
    approval_id = maker.request_approval("device.code.write", "write a")
    deciders = [Workflow(PlainEngine(), log, approval_path=path) for _ in range(4)]

    def decide(index: int) -> dict:
        verdict = "approve" if index % 2 == 0 else "deny"
        return asyncio.run(deciders[index].approve(approval_id, verdict))

    with ThreadPoolExecutor(max_workers=4) as pool:
        results = list(pool.map(decide, range(4)))

    assert len({result["status"] for result in results}) == 1
    kinds = [event["kind"] for event in log.replay()]
    decisions = [kind for kind in kinds if kind.startswith("approval.") and kind != "approval.requested"]
    assert len(decisions) == 1
    observer = Workflow(PlainEngine(), log, approval_path=path)
    assert observer.approval_status(approval_id) == results[0]["status"]


def test_shared_inbox_allocates_unique_ids(tmp_path: Path) -> None:
    log = EventLog(tmp_path / "events.jsonl")
    path = tmp_path / "approvals.json"
    first = Workflow(PlainEngine(), log, approval_path=path)
    second = Workflow(PlainEngine(), log, approval_path=path)
    one = first.request_approval("a", "first")
    two = second.request_approval("b", "second")
    assert one != two
    rows = second.pending_approvals()
    assert {row["approval_id"] for row in rows} == {one, two}


async def test_unknown_ids_and_repeated_decisions_are_safe(tmp_path: Path) -> None:
    workflow = _workflow(tmp_path)
    assert workflow.approval_status("apr-9999") == "unknown"
    assert workflow.approval_fingerprint("apr-9999") == ""
    assert (await workflow.approve("apr-9999", "approve"))["status"] == "unknown"

    approval_id = workflow.request_approval("action", "detail", fingerprint="fp")
    assert (await workflow.approve(approval_id, "deny"))["status"] == "denied"
    # An already-decided id never flips, even on a conflicting second verdict.
    assert (await workflow.approve(approval_id, "approve"))["status"] == "denied"
    assert workflow.approval_status(approval_id, "action") == "denied"
    assert workflow.approval_status(approval_id, "other") == "mismatch"
    kinds = _kinds(workflow.log)
    assert kinds.count("approval.denied") == 1 and "approval.approved" not in kinds

    with pytest.raises(ValueError):
        await workflow.approve(approval_id, "maybe")
    with pytest.raises(ValueError):
        await workflow.approve(42, "yes")  # type: ignore[arg-type]


# -- oversized payloads --------------------------------------------------------


def test_oversized_inputs_are_rejected_before_writing(tmp_path: Path) -> None:
    log_path = tmp_path / "events.jsonl"
    log = EventLog(log_path)
    with pytest.raises(PayloadTooLarge):
        log.append("probe", payload={"blob": "x" * (MAX_PAYLOAD_BYTES + 1)})
    with pytest.raises(PayloadTooLarge):
        log.append("x" * (MAX_PAYLOAD_BYTES + 1))
    with pytest.raises(PayloadTooLarge):
        log.append("probe", session="x" * (MAX_PAYLOAD_BYTES + 1))
    assert not log_path.exists()

    workflow = Workflow(PlainEngine(), log, approval_path=tmp_path / "approvals.json")
    with pytest.raises(PayloadTooLarge):
        workflow.request_approval("a" * (MAX_PAYLOAD_BYTES + 1), "detail")
    assert not (tmp_path / "approvals.json").exists()
    assert log.replay() == []


def test_oversized_approval_inbox_fails_closed(tmp_path: Path) -> None:
    path = tmp_path / "approvals.json"
    path.write_text("x" * (MAX_PAYLOAD_BYTES * 4 + 1), encoding="utf-8")
    workflow = Workflow(PlainEngine(), EventLog(tmp_path / "events.jsonl"), approval_path=path)
    with pytest.raises(ValueError):
        workflow.request_approval("action", "detail")
    assert workflow.pending_approvals() == []


# -- recursive structures and credential patterns ------------------------------


def test_sanitize_handles_cycles_deep_nesting_and_shared_references() -> None:
    node: dict[str, Any] = {"safe": 1, "secret": "drop", "children": []}
    node["self"] = node
    node["children"].append(node)
    out = sanitize(node)
    assert out["self"] == "[cycle]"
    assert out["children"] == ["[cycle]"]
    assert "secret" not in out

    shared = {"id": 1}
    assert sanitize({"a": shared, "b": shared}) == {"a": {"id": 1}, "b": {"id": 1}}

    deep: dict[str, Any] = {}
    cursor = deep
    for _ in range(200):
        cursor["next"] = {}
        cursor = cursor["next"]
    assert "[truncated]" in json.dumps(sanitize(deep))


def test_cyclic_payload_can_still_be_appended_to_the_event_log(tmp_path: Path) -> None:
    payload: dict[str, Any] = {"ok": True, "token": "drop", "items": []}
    payload["items"].append(payload)
    event = EventLog(tmp_path / "events.jsonl").append("probe", payload=payload)
    assert event["payload"]["items"] == ["[cycle]"]
    assert "token" not in json.dumps(event)
    assert EventLog(tmp_path / "events.jsonl").replay()[0]["payload"] == event["payload"]


@pytest.mark.parametrize(
    ("text", "secret"),
    [
        ("Authorization: Bearer abcdef1234567890", "abcdef1234567890"),
        ("token: 'a secret with spaces'", "a secret with spaces"),
        ("AWS key AKIAIOSFODNN7EXAMPLE", "AKIAIOSFODNN7EXAMPLE"),
        (
            "jwt eyJhbGciOi123456.eyJzdWIiOiJ123456.SflKxwRJSMeKKF2QT",
            "eyJhbGciOi123456",
        ),
        ("https://user:hunter2@host/x", "hunter2"),
        ("api_key=KEYVALUE123", "KEYVALUE123"),
        ("digest " + "a" * 32, "a" * 32),
    ],
)
def test_redact_text_removes_credential_patterns(text: str, secret: str) -> None:
    redacted = redact_text(text)
    assert secret not in redacted


def test_sanitize_redacts_string_values_and_new_secret_keys() -> None:
    result = sanitize(
        {
            "note": "Authorization: Bearer abcdef1234567890",
            "api_key": "drop",
            "myJwtValue": "drop",
            "monkey": "keep",
            "nested": [{"password": "drop", "id": 7}],
        }
    )
    assert result == {
        "note": "Authorization: [redacted] [redacted]",
        "monkey": "keep",
        "nested": [{"id": 7}],
    }
    assert is_secret_key("jwt") and is_secret_key("myPassphrase")
    assert not is_secret_key("keyboard") and not is_secret_key("tokenize")


# -- audit completeness --------------------------------------------------------


def test_torn_tail_is_quarantined_and_new_event_stays_replayable(tmp_path: Path) -> None:
    path = tmp_path / "events.jsonl"
    path.write_text('{"seq":99,"kind":"tor', encoding="utf-8")
    path.chmod(0o600)
    event = EventLog(path).append("fresh", payload={"n": 1})
    assert event["seq"] == 1
    events = EventLog(path).replay()
    assert [item["kind"] for item in events] == ["fresh"]
    assert stat.S_IMODE(path.stat().st_mode) == 0o600


def test_no_secret_echo_in_log_or_approval_inbox(tmp_path: Path) -> None:
    secret = "AGENT08_SECRET_9f3a"
    workflow = _workflow(tmp_path, durable=True)
    approval_id = workflow.request_approval(
        "device.system.run", f"TOKEN={secret} curl https://example.invalid", fingerprint="fp"
    )
    assert secret not in (tmp_path / "events.jsonl").read_text(encoding="utf-8")
    assert secret not in (tmp_path / "approvals.json").read_text(encoding="utf-8")
    assert secret not in json.dumps(workflow.pending_approvals())
    assert asyncio.run(workflow.approve(approval_id, "approve"))["status"] == "approved"
    assert "detail" not in (tmp_path / "events.jsonl").read_text(encoding="utf-8")
