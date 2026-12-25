"""Agent 06: CLI visibility, JSON hygiene, validation and launcher wiring.

All collaborators are injected locally; nothing here touches the network, a
real Home directory outside tmp_path, or a running daemon.
"""

from __future__ import annotations

import json
import os
import sys
from pathlib import Path

import pytest
from muse_cli_bridge import cli
from muse_cli_bridge.device.tools import ToolError
from muse_cli_bridge.models import Chunk

SECRET = "hatch_sess=AGENT06_SUPERSECRET"


def test_device_help_documents_mode_auto_without_readme(capsys):
    with pytest.raises(SystemExit) as exc:
        cli.main(["device", "--help"])
    assert exc.value.code == 0
    out = capsys.readouterr().out
    assert "device mode auto" in out
    assert "on-request" in out and "trusted" in out
    assert "device autostart" in out


def test_device_mode_help_explains_all_three_modes(capsys):
    with pytest.raises(SystemExit) as exc:
        cli.main(["device", "mode", "--help"])
    assert exc.value.code == 0
    out = capsys.readouterr().out
    assert "on-request" in out and "trusted" in out and "auto" in out
    assert "without approval" in out
    assert "{on-request|trusted|auto}" in out


def test_device_mode_still_sets_and_reads_auto_with_fail_closed_error(
    capsys, monkeypatch, tmp_path
):
    monkeypatch.setenv("HOME", str(tmp_path))
    assert cli.main(["device", "mode"]) == 0
    assert json.loads(capsys.readouterr().out) == {"mode": "on-request"}
    assert cli.main(["device", "mode", "auto", "--json"]) == 0
    assert json.loads(capsys.readouterr().out) == {"mode": "auto"}
    assert cli.main(["device", "mode"]) == 0
    assert json.loads(capsys.readouterr().out) == {"mode": "auto"}
    # Runtime validation stays exit-1 with the fixed code, not argparse exit-2.
    assert cli.main(["device", "mode", "bogus"]) == 1
    assert capsys.readouterr().err.strip() == "error: invalid_approval_mode"


def test_json_line_is_deterministic_and_utf8():
    assert cli._json_line({"b": 1, "a": "héllo"}) == '{"a": "héllo", "b": 1}'


def test_exec_json_never_echoes_engine_error_payload(capsys, monkeypatch):
    class LeakyEngine:
        async def chat(self, _req):
            yield Chunk(kind="text_delta", text="partial")
            yield Chunk(kind="error", text=SECRET, data={"upstream": SECRET, "code": 7})

        async def close(self) -> None:
            return None

    monkeypatch.setattr(cli, "_engine_for", lambda _name: LeakyEngine())
    assert cli.main(["exec", "--json", "hello"]) == 1
    captured = capsys.readouterr()
    rows = [json.loads(line) for line in captured.out.splitlines()]
    assert rows == [
        {"kind": "text_delta", "text": "partial", "data": {}},
        {"kind": "error", "text": "engine error", "data": {}},
    ]
    assert SECRET not in captured.out + captured.err
    assert "Traceback" not in captured.err


def test_exec_rejects_empty_prompt_before_building_an_engine(capsys, monkeypatch):
    def no_engine(_name):  # pragma: no cover - must not run
        raise AssertionError("no engine for an empty prompt")

    monkeypatch.setattr(cli, "_engine_for", no_engine)
    assert cli.main(["exec", "   "]) == 1
    assert capsys.readouterr().err.strip() == "error: a prompt is required"


def test_device_approve_json_has_no_prompt_on_stdout(capsys, monkeypatch):
    class StubWorkflow:
        def pending_approvals(self):
            return [{"approval_id": "ap-1", "action": "device.code.write", "detail": "write x"}]

        async def approve(self, approval_id, decision):
            return {"approval_id": approval_id, "status": "approved" if decision == "yes" else "denied"}

    monkeypatch.setattr(cli, "_device_workflow_factory", lambda *a, **k: StubWorkflow())

    def no_prompt(_prompt=""):  # pragma: no cover - machine mode must not prompt
        raise AssertionError("input() would pollute the JSON line")

    monkeypatch.setattr("builtins.input", no_prompt)
    assert cli.main(["device", "approve", "ap-1", "--json"]) == 1
    captured = capsys.readouterr()
    assert captured.out == ""
    assert "--yes or --no is required with --json" in captured.err

    assert cli.main(["device", "approve", "ap-1", "--yes", "--json"]) == 0
    assert json.loads(capsys.readouterr().out) == {"approval_id": "ap-1", "status": "approved"}
    assert cli.main(["device", "approve", "", "--yes", "--json"]) == 1
    assert capsys.readouterr().err.strip() == "error: unknown approval"


def test_device_refresh_json_whitelists_collaborator_fields(capsys, monkeypatch):
    class Auth:
        def refresh(self):
            return {
                "status": "refreshed",
                "enrolled": True,
                "message": "ok",
                "vm_auth_token": SECRET,
                "vm_id": "vm-agent06",
            }

    monkeypatch.setattr(cli, "_device_auth_factory", lambda: Auth())
    assert cli.main(["device", "refresh", "--json"]) == 0
    captured = capsys.readouterr()
    assert json.loads(captured.out) == {
        "status": "refreshed",
        "enrolled": True,
        "message": "device token refreshed",
    }
    assert SECRET not in captured.out + captured.err


def test_daemon_rejects_blank_workspace_before_building_a_link(capsys, monkeypatch):
    def no_link(*_args, **_kwargs):  # pragma: no cover - must not run
        raise AssertionError("blank root must fail before link creation")

    monkeypatch.setattr(cli, "_device_link_factory", no_link, raising=False)
    assert cli.main(["device", "daemon", "--workspace", ""]) == 1
    assert capsys.readouterr().err.strip() == "error: invalid workspace"


def test_daemon_invalid_root_is_a_fixed_error_not_a_traceback(capsys, monkeypatch, tmp_path):
    class Auth:
        def refresh(self):
            return {"status": "refreshed"}

        def vm_credentials(self):
            return {"vm_id": "vm-agent06", "vm_auth_token": SECRET}

        def node_id(self):
            return "homelink-agent06"

    monkeypatch.setattr(cli, "_device_auth_factory", lambda: Auth(), raising=False)
    missing = tmp_path / "does-not-exist"
    assert cli.main(["device", "daemon", "--workspace", str(missing)]) == 1
    captured = capsys.readouterr()
    assert captured.err.strip() == "error: invalid_workspace"
    assert str(missing) not in captured.err
    assert SECRET not in captured.out + captured.err
    assert "Traceback" not in captured.err


def test_main_fail_closed_net_only_prints_fixed_codes(capsys, monkeypatch):
    def boom_fixed(_args):
        raise ToolError("invalid_workspace")

    monkeypatch.setattr(cli, "_device_status", boom_fixed, raising=False)
    assert cli.main(["device", "status"]) == 1
    assert capsys.readouterr().err.strip() == "error: invalid_workspace"

    def boom_leaky(_args):
        raise ToolError(SECRET)

    monkeypatch.setattr(cli, "_device_status", boom_leaky, raising=False)
    assert cli.main(["device", "status"]) == 1
    captured = capsys.readouterr()
    assert captured.err.strip() == "error: internal error"
    assert SECRET not in captured.err
    assert "Traceback" not in captured.err


def test_child_python_resolution_prefers_non_blank_override(monkeypatch):
    monkeypatch.delenv("MUSE_CLI_PYTHON", raising=False)
    assert cli._child_python() == sys.executable
    monkeypatch.setenv("MUSE_CLI_PYTHON", "   ")
    assert cli._child_python() == sys.executable
    monkeypatch.setenv("MUSE_CLI_PYTHON", "/custom/python")
    assert cli._child_python() == "/custom/python"


def test_pro_tui_primes_python_and_pythonpath_for_blank_override(monkeypatch):
    calls: list[tuple[str, list[str]]] = []
    monkeypatch.delenv("MUSE_TUI_PRO", raising=False)
    monkeypatch.delenv("MUSE_CLI_PYTHON", raising=False)
    monkeypatch.delenv("PYTHONPATH", raising=False)
    monkeypatch.setattr(cli.shutil, "which", lambda name: "/usr/bin/bun" if name == "bun" else None)
    monkeypatch.setattr(os, "execvp", lambda file, argv: calls.append((file, argv)))
    assert cli.main(["tui", "--pro"]) == 0
    assert calls and calls[0][0] == "/usr/bin/bun"
    assert os.environ["MUSE_CLI_PYTHON"] == sys.executable
    assert str(Path(cli.__file__).resolve().parents[1]) in os.environ["PYTHONPATH"]


def test_pro_tui_keeps_explicit_python_override(monkeypatch):
    monkeypatch.setenv("MUSE_CLI_PYTHON", "/custom/python")
    monkeypatch.setattr(cli.shutil, "which", lambda name: "/usr/bin/bun" if name == "bun" else None)
    monkeypatch.setattr(os, "execvp", lambda file, argv: None)
    assert cli.main(["tui", "--pro"]) == 0
    assert os.environ["MUSE_CLI_PYTHON"] == "/custom/python"


def test_pro_tui_missing_assets_reports_fixed_error(capsys, monkeypatch):
    real_is_file = Path.is_file

    def no_tui_asset(path: Path) -> bool:
        if str(path).endswith("muse-tui/src/main.tsx"):
            return False
        return real_is_file(path)

    monkeypatch.setattr(Path, "is_file", no_tui_asset)
    monkeypatch.setattr(cli.shutil, "which", lambda name: "/usr/bin/bun" if name == "bun" else None)
    monkeypatch.setattr(os, "execvp", lambda *_a, **_k: pytest.fail("must not exec"))
    assert cli.main(["tui", "--pro"]) == 1
    assert capsys.readouterr().err.strip() == "error: pro TUI assets are not installed"


def test_autostart_install_json_keeps_stdout_pure(capsys, monkeypatch, tmp_path):
    from muse_cli_bridge.device import autostart
    from muse_cli_bridge.device.autostart import INSTALL_COMMANDS

    monkeypatch.setenv("XDG_CONFIG_HOME", str(tmp_path))
    monkeypatch.setattr(
        autostart, "find_executable", lambda: "/usr/local/bin/muse-cli-bridge", raising=False
    )
    monkeypatch.setattr(autostart, "_default_roots", lambda: [str(tmp_path)], raising=False)
    monkeypatch.setattr(cli.shutil, "which", lambda name: "/usr/local/bin/muse-cli-bridge")
    monkeypatch.setattr(os, "system", lambda *_a, **_k: pytest.fail("no shell"))
    monkeypatch.setattr(os, "execvp", lambda *_a, **_k: pytest.fail("no exec"))
    assert cli.main(["device", "autostart", "install", "--json"]) == 0
    captured = capsys.readouterr()
    assert json.loads(captured.out)["installed"] is True
    for command in INSTALL_COMMANDS:
        assert command in captured.err
        assert command not in captured.out
