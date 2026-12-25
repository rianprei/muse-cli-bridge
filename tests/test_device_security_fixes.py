"""Offline regression tests for the nine device-daemon security findings."""

from __future__ import annotations

import asyncio
import json
import os
import time

import pytest
from muse_cli_bridge import cli
from muse_cli_bridge.device.dedupe import DedupeJournal
from muse_cli_bridge.device.framing import (
    ControlMessageDecoder,
    decode_service,
    decode_service_frame,
    decode_transport_frame,
    encode_control_message,
)
from muse_cli_bridge.device.link import DeviceLink
from muse_cli_bridge.device.tools import DEFAULT_COMMANDS, DeviceTools
from muse_cli_bridge.models import ChatRequest, Chunk, Health
from muse_cli_bridge.sanitize import redact_text
from muse_cli_bridge.workflow import EventLog, Workflow


class StubEngine:
    name = "stub"

    def capabilities(self):
        return frozenset()

    async def health(self):
        return Health(status="ok")

    async def chat(self, req: ChatRequest):
        if False:  # pragma: no cover - async iterator marker
            yield Chunk(kind="final")
        return

    async def close(self):
        return None


class FakeTransport:
    def __init__(self) -> None:
        self.inbound: asyncio.Queue[dict] = asyncio.Queue()
        self.sent: list[bytes] = []

    async def connect(self, vm_id: str, token: str) -> None:
        return None

    async def send_frames(self, frames: list[bytes]) -> None:
        self.sent.extend(frames)

    async def recv_frame(self, timeout: float | None = None) -> dict | None:
        return await asyncio.wait_for(self.inbound.get(), timeout=0.05)

    async def close(self) -> None:
        return None


class CountingTools:
    def __init__(self, result: dict | None = None) -> None:
        self.calls: list[tuple[str, str, dict]] = []
        self.result = result or {"ok": True, "payload": {"ok": 1}}

    async def dispatch(self, command, params, *, invoke_id=None):
        self.calls.append((invoke_id or "", command, params))
        return self.result

    async def close(self) -> None:
        return None


def messages(frames: list[bytes]) -> list[dict]:
    decoder = ControlMessageDecoder()
    out: list[dict] = []
    for frame in frames:
        _id, _index, _count, record = decode_transport_frame(frame)
        _service, service_frame = decode_service(record)
        out.extend(decoder.feed(decode_service_frame(service_frame)["body"]))
    return out


def control(message: dict) -> dict:
    return {
        "id": 1,
        "type": "response",
        "status": 200,
        "body": encode_control_message(message),
        "end": False,
    }


async def until(predicate, timeout_s: float = 2.0) -> None:
    deadline = time.monotonic() + timeout_s
    while time.monotonic() < deadline:
        if predicate():
            return
        await asyncio.sleep(0.005)
    pytest.fail("condition not met in time")


def make_tools(ws, workflow, *, approver=None, wait_s: float = 1.0):
    return DeviceTools(
        ws,
        workflow=workflow,
        event_log=getattr(workflow, "log", None),
        on_approval=approver,
        approval_wait_s=wait_s,
    )


# --- 1. blind approval -------------------------------------------------------


def test_approval_detail_contains_real_command_and_path(tmp_path):
    ws = tmp_path / "ws"
    ws.mkdir()
    workflow = Workflow(StubEngine(), EventLog(tmp_path / "events.jsonl"))
    holder: list[DeviceTools] = []
    seen: list[str] = []

    async def approver(approval_id: str, _command: str) -> None:
        seen.extend(item["detail"] for item in workflow.pending_approvals())
        await holder[0].approve(approval_id, "yes")

    tools = make_tools(ws, workflow, approver=approver)
    holder.append(tools)
    command = "printf COMPLETED_SHELL_COMMAND"
    result = asyncio.run(
        tools.dispatch("system.run", {"command": command, "cwd": "."})
    )
    assert result["ok"] is True
    assert any(command in detail and "shell command in" in detail for detail in seen)

    written = asyncio.run(
        tools.dispatch("code.write", {"path": "target.txt", "content": "hello"})
    )
    assert written["ok"] is True
    assert any("write target.txt" in detail for detail in seen)

    rows = workflow.pending_approvals()
    assert all({"approval_id", "action", "detail"} <= set(row) for row in rows)
    asyncio.run(tools.close())


def test_approval_detail_never_contains_token_or_cookie_values(tmp_path):
    ws = tmp_path / "ws"
    ws.mkdir()
    workflow = Workflow(StubEngine(), EventLog(tmp_path / "events.jsonl"))
    captured: list[str] = []
    holder: list[DeviceTools] = []

    async def approver(approval_id: str, _command: str) -> None:
        captured.extend(item["detail"] for item in workflow.pending_approvals())
        await holder[0].approve(approval_id, "yes")

    tools = make_tools(ws, workflow, approver=approver)
    holder.append(tools)
    secret_cmd = (
        "TOKEN=SUPERSECRET_COOKIE_VALUE "
        "curl -H 'Authorization: Bearer mgst_abcdefghijklmnop' https://example.invalid"
    )
    result = asyncio.run(tools.dispatch("system.run", {"command": secret_cmd}))
    assert result["ok"] is True
    text = "\n".join(captured)
    assert "SUPERSECRET_COOKIE_VALUE" not in text
    assert "mgst_abcdefghijklmnop" not in text
    assert "curl" in text  # the real command remains legible
    assert "SUPERSECRET_COOKIE_VALUE" not in (
        tmp_path / "events.jsonl"
    ).read_text(encoding="utf-8")
    asyncio.run(tools.close())


def test_redact_text_scrubs_common_credential_shapes():
    text = (
        "api_key=KEYVALUE123 cookie: COOKIEVALUE99 "
        "postgres://user:hunter2@db.invalid/x Bearer abcdef1234567890"
    )
    redacted = redact_text(text)
    for secret in ("KEYVALUE123", "COOKIEVALUE99", "hunter2", "abcdef1234567890"):
        assert secret not in redacted
    assert "postgres://" in redacted


# --- 3./4. approval channel, replay and fingerprint --------------------------


def test_cli_approve_updates_shared_approval_inbox(capsys, monkeypatch, tmp_path):
    path = tmp_path / "approvals.json"
    log = EventLog(tmp_path / "events.jsonl")
    daemon_workflow = Workflow(
        StubEngine(), log, approval_path=path, workdir=tmp_path
    )
    approval_id = daemon_workflow.request_approval(
        "device.system.run", "shell command in .: echo SAFE"
    )
    assert daemon_workflow.approval_status(approval_id) == "pending"

    cli_workflow = Workflow(
        StubEngine(), log, approval_path=path, workdir=tmp_path
    )
    monkeypatch.setattr(cli, "_device_workflow_factory", lambda *a, **k: cli_workflow)
    assert cli.main(["device", "approve", approval_id, "--yes", "--json"]) == 0
    assert json.loads(capsys.readouterr().out)["status"] == "approved"
    # The daemon process observes the decision through the shared inbox.
    assert daemon_workflow.approval_status(approval_id) == "approved"
    assert cli_workflow.approval_fingerprint(approval_id) == ""


def test_stale_grant_cannot_authorize_a_different_request(tmp_path):
    ws = tmp_path / "ws"
    ws.mkdir()
    workflow = Workflow(StubEngine(), EventLog(tmp_path / "events.jsonl"))
    captured: list[str] = []
    holder: list[DeviceTools] = []

    async def approver(approval_id: str, _command: str) -> None:
        captured.append(approval_id)
        await holder[0].approve(approval_id, "yes" if len(captured) == 1 else "no")

    tools = make_tools(ws, workflow, approver=approver)
    holder.append(tools)
    first = asyncio.run(tools.dispatch("code.write", {"path": "a.txt", "content": "1"}))
    assert first["ok"] is True

    # The remote tries to reuse the previously granted id for a new write.
    replay = asyncio.run(
        tools.dispatch(
            "code.write",
            {"path": "b.txt", "content": "2", "approval_id": captured[0]},
        )
    )
    assert replay == {"ok": False, "error": "approval_denied"}
    assert not (ws / "b.txt").exists()
    assert len(captured) == 2, "a fresh approval must be issued"


def test_fingerprint_mismatch_issues_fresh_approval_then_denies(tmp_path, monkeypatch):
    ws = tmp_path / "ws"
    ws.mkdir()
    workflow = Workflow(StubEngine(), EventLog(tmp_path / "events.jsonl"))
    monkeypatch.setattr(workflow, "approval_fingerprint", lambda _id: "stale-fingerprint")
    approvals: list[str] = []

    async def approver(approval_id: str, _command: str) -> None:
        approvals.append(approval_id)
        await workflow.approve(approval_id, "yes")

    tools = make_tools(ws, workflow, approver=approver)
    denied = asyncio.run(tools.dispatch("code.write", {"path": "a", "content": "b"}))
    assert denied == {"ok": False, "error": "approval_denied"}
    assert len(approvals) == 2
    assert not (ws / "a").exists()
    asyncio.run(tools.close())


def test_daemon_factory_wires_approval_channel_and_dedupe(monkeypatch, tmp_path):

    class Auth:
        def vm_credentials(self):
            return {"vm_id": "vm-abc", "vm_auth_token": "VM_SECRET"}

        def node_id(self):
            return "homelink-abc123"

    monkeypatch.setattr(cli, "_device_auth_factory", lambda: Auth(), raising=False)
    monkeypatch.setattr(
        cli,
        "_device_workflow_factory",
        lambda *a, **k: Workflow(StubEngine(), EventLog(tmp_path / "e.jsonl")),
        raising=False,
    )
    link = cli._device_link_factory(tmp_path)
    assert callable(link.tools._on_approval)
    assert link.journal is not None
    assert not link.once


# --- 2. orphaned foreground process -----------------------------------------


def test_cancelled_invoke_terminates_the_process_group(tmp_path):
    ws = tmp_path / "ws"
    ws.mkdir()
    workflow = Workflow(StubEngine(), EventLog(tmp_path / "events.jsonl"))
    pidfile = tmp_path / "pid"

    async def approver(approval_id: str, _command: str) -> None:
        await workflow.approve(approval_id, "yes")

    tools = make_tools(ws, workflow, approver=approver)
    assert pidfile.parent.exists()

    async def scenario() -> None:
        task = asyncio.create_task(
            tools.dispatch(
                "system.run",
                {"command": f"echo $$ > {pidfile}; sleep 100000", "timeout_ms": 60000},
            )
        )
        await until(lambda: pidfile.exists() and pidfile.read_text().strip().isdigit(), 3.0)
        pgid = int(pidfile.read_text().strip())
        task.cancel()
        with pytest.raises(asyncio.CancelledError):
            await task
        # Give the shielded reaper a moment to finish SIGTERM/SIGKILL + wait().
        for _ in range(100):
            try:
                os.killpg(pgid, 0)
            except ProcessLookupError:
                break
            await asyncio.sleep(0.02)
        else:
            pytest.fail("process group survived invoke cancellation")
        with pytest.raises(ProcessLookupError):
            os.killpg(pgid, 0)

    asyncio.run(scenario())
    asyncio.run(tools.close())


# --- 5. symlink and hardlink safety -----------------------------------------


def test_symlink_and_hardlink_files_are_rejected_and_untouched(tmp_path):
    ws = tmp_path / "ws"
    ws.mkdir()
    outside = tmp_path / "outside.txt"
    outside.write_text("OUTSIDE_SECRET", encoding="utf-8")
    (ws / "link").symlink_to(outside)
    os.link(outside, ws / "hard")

    workflow = Workflow(StubEngine(), EventLog(tmp_path / "events.jsonl"))

    async def approver(approval_id: str, _command: str) -> None:
        await workflow.approve(approval_id, "yes")

    tools = make_tools(ws, workflow, approver=approver)
    # A symlink that escapes the workspace is rejected at path resolution.
    for command, params in (
        ("code.read", {"path": "link"}),
        ("code.write", {"path": "link", "content": "OVERWRITTEN"}),
    ):
        result = asyncio.run(tools.dispatch(command, params))
        assert result["ok"] is False and result["error"] in {
            "path_outside_workspace", "unsafe_file"
        }, command

    # A same-workspace symlink and a hardlink pass containment but must still
    # be refused by the fd-level regular-file / link-count checks.
    (ws / "inner.txt").write_text("INNER", encoding="utf-8")
    (ws / "inner-link").symlink_to(ws / "inner.txt")
    for name in ("inner-link", "hard"):
        read = asyncio.run(tools.dispatch("code.read", {"path": name}))
        assert read == {"ok": False, "error": "unsafe_file"}, name
        written = asyncio.run(
            tools.dispatch("code.write", {"path": name, "content": "OVERWRITTEN"})
        )
        assert written == {"ok": False, "error": "unsafe_file"}, name
        edited = asyncio.run(
            tools.dispatch(
                "code.edit", {"path": name, "old_string": "OUTSIDE", "new_string": "X"}
            )
        )
        assert edited == {"ok": False, "error": "unsafe_file"}, name
    assert outside.read_text(encoding="utf-8") == "OUTSIDE_SECRET"
    assert (ws / "inner.txt").read_text(encoding="utf-8") == "INNER"
    asyncio.run(tools.close())


# --- 6. bounded send locks ---------------------------------------------------


def test_send_locks_are_pruned_for_many_unique_ids():
    async def scenario() -> None:
        transport = FakeTransport()
        link = DeviceLink(
            {"vm_id": "vm", "vm_auth_token": "token"},
            "homelink-abc",
            transport=transport,
            tools=CountingTools(),
        )
        for index in range(5000):
            await link._send_result_once(f"inv-{index}", {"ok": True, "payload": {}})
        assert len(transport.sent) == 5000
        assert len(link._send_locks) == 0
        assert len(link._sent) <= 8192

    asyncio.run(scenario())


# --- 7. replay after restart -------------------------------------------------


def test_mutating_invoke_replay_after_restart_is_already_completed(tmp_path):
    path = tmp_path / "device-dedupe.json"

    async def scenario() -> None:
        invoke = {
            "id": "inv-replay",
            "method": "link.invoke",
            "command": "code.write",
            "params": {"path": "a.txt", "content": "x"},
        }
        tools1 = CountingTools()
        link1 = DeviceLink(
            {"vm_id": "vm", "vm_auth_token": "token"},
            "homelink-abc",
            transport=FakeTransport(),
            tools=tools1,
            journal=DedupeJournal(path),
        )
        link1._registered.set()
        link1._dispatch_invoke(invoke)
        await until(lambda: len(tools1.calls) == 1)

        tools2 = CountingTools()
        link2 = DeviceLink(
            {"vm_id": "vm", "vm_auth_token": "token"},
            "homelink-abc",
            transport=FakeTransport(),
            tools=tools2,
            journal=DedupeJournal(path),
        )
        link2._registered.set()
        link2._dispatch_invoke(invoke)
        await until(
            lambda: any(
                m.get("method") == "link.result" for m in messages(link2.transport.sent)
            )
        )
        result = next(m for m in messages(link2.transport.sent) if m.get("method") == "link.result")
        assert result["error"] == "already_completed"
        assert tools2.calls == []
        assert len(DedupeJournal(path)._ids) == 1

    asyncio.run(scenario())


def test_dedupe_journal_is_bounded_and_0600(tmp_path):
    path = tmp_path / "device-dedupe.json"
    journal = DedupeJournal(path, cap=8)
    for index in range(20):
        journal.add(f"inv-{index}")
    assert len(journal._ids) == 8
    assert journal.seen("inv-19") is True
    assert journal.seen("inv-0") is False
    assert path.stat().st_mode & 0o777 == 0o600
    assert DedupeJournal(path, cap=8).seen("inv-19") is True


# --- 8. OTP no longer in argv ------------------------------------------------


def test_enroll_otp_is_read_without_echo(capsys, monkeypatch):
    seen: list[str] = []

    class Auth:
        async def enroll(self, contact=None, otp=None):
            seen.append(f"{contact}:{otp}")
            return {"status": "enrolled"}

    monkeypatch.setattr(cli, "_device_auth_factory", lambda: Auth(), raising=False)
    monkeypatch.setattr(
        cli, "getpass", type("G", (), {"getpass": staticmethod(lambda prompt="": "123456")})()
    )
    assert cli.main(["device", "enroll"]) == 0
    assert seen == ["None:123456"]
    captured = capsys.readouterr()
    assert "123456" not in captured.out + captured.err


def test_enroll_rejects_otp_flag_and_getpass_errors(capsys, monkeypatch):
    from muse_cli_bridge.device.auth import AuthError

    with pytest.raises(SystemExit):
        cli.main(["device", "enroll", "--contact", "a@b.c", "--otp", "123456"])

    class Auth:
        async def enroll(self, contact=None, otp=None):
            raise AuthError("send_otp_failed")

    monkeypatch.setattr(cli, "_device_auth_factory", lambda: Auth(), raising=False)

    def fail(_prompt=""):
        raise EOFError()

    monkeypatch.setattr(
        cli, "getpass", type("G", (), {"getpass": staticmethod(fail)})()
    )
    assert cli.main(["device", "enroll"]) == 1
    assert "verification code" in capsys.readouterr().err


# --- 9. background shell deadline -------------------------------------------


def test_background_shell_is_killed_at_its_approved_timeout(tmp_path):
    assert "not a chroot" in DEFAULT_COMMANDS["system.run"]["description"]
    ws = tmp_path / "ws"
    ws.mkdir()
    workflow = Workflow(StubEngine(), EventLog(tmp_path / "events.jsonl"))

    async def approver(approval_id: str, _command: str) -> None:
        await workflow.approve(approval_id, "yes")

    tools = make_tools(ws, workflow, approver=approver)

    async def scenario() -> None:
        started = await tools.dispatch(
            "system.run", {"command": "sleep 100000", "background": True, "timeout_ms": 1500}
        )
        assert started["ok"] is True
        shell_id = started["payload"]["id"]
        deadline = time.monotonic() + 6
        while time.monotonic() < deadline:
            listing = await tools.dispatch("shell.list", {})
            shell = next(s for s in listing["payload"]["shells"] if s["id"] == shell_id)
            if not shell["running"]:
                break
            await asyncio.sleep(0.1)
        else:
            pytest.fail("background shell outlived its approved timeout")
        assert time.monotonic() < deadline

    asyncio.run(scenario())
    asyncio.run(tools.close())


def test_cli_approvals_lists_full_detail(capsys, monkeypatch, tmp_path):
    workflow = Workflow(
        StubEngine(),
        EventLog(tmp_path / "events.jsonl"),
        approval_path=tmp_path / "approvals.json",
    )
    workflow.request_approval("device.code.write", "write src/main.py (42 bytes)")
    monkeypatch.setattr(cli, "_device_workflow_factory", lambda *a, **k: workflow)
    assert cli.main(["device", "approvals"]) == 0
    assert "write src/main.py (42 bytes)" in capsys.readouterr().out

    assert cli.main(["device", "approvals", "--json"]) == 0
    rows = json.loads(capsys.readouterr().out.strip().splitlines()[-1])
    assert rows[0]["detail"] == "write src/main.py (42 bytes)"
    assert rows[0]["action"] == "device.code.write"


def test_cli_approve_denies_from_stdin(capsys, monkeypatch, tmp_path):
    workflow = Workflow(
        StubEngine(),
        EventLog(tmp_path / "events.jsonl"),
        approval_path=tmp_path / "approvals.json",
    )
    approval_id = workflow.request_approval("device.system.run", "shell command in .: rm x")
    monkeypatch.setattr(cli, "_device_workflow_factory", lambda *a, **k: workflow)
    monkeypatch.setattr("builtins.input", lambda _prompt="": "no")
    assert cli.main(["device", "approve", approval_id]) == 0
    assert json.loads(capsys.readouterr().out)["status"] == "denied"
    assert workflow.approval_status(approval_id) == "denied"


@pytest.fixture(autouse=True)
def _isolated_approval_home(tmp_path, monkeypatch):
    """These tests assume the default on-request posture, not the operator's."""
    home = tmp_path / "home"
    home.mkdir(exist_ok=True)
    monkeypatch.setenv("HOME", str(home))
