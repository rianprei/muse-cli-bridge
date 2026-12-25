"""Wave 2: TUI workspace methods and the headless-daemon autostart unit.

Everything is offline: a tmp config file, a tmp XDG_CONFIG_HOME and injected
executable paths. No systemctl, subprocess, credential value or real HOME is
used by any test.
"""

from __future__ import annotations

import asyncio
import json
import os
from pathlib import Path
from typing import Any

import muse_cli_bridge.__main__ as bridge_main
from muse_cli_bridge import cli
from muse_cli_bridge.device import autostart
from muse_cli_bridge.device import tools as tools_mod
from muse_cli_bridge.device.autostart import (
    INSTALL_COMMANDS,
    AutostartError,
    build_unit,
)
from muse_cli_bridge.models import ChatRequest, Chunk, Health
from muse_cli_bridge.tui_bridge import (
    WORKSPACE_CONFIG_INVALID,
    WORKSPACE_INVALID,
    WORKSPACE_ROOT_FORBIDDEN,
    TuiBridge,
)

SECRET = "PRIVATE_TOKEN_VALUE_4412"


class NoRunner:
    async def run(self, *_args: Any, **_kwargs: Any) -> dict:
        raise AssertionError("workspace methods must never delegate to a CLI child")


class StubEngine:
    name = "stub"

    def capabilities(self) -> frozenset[str]:
        return frozenset()

    async def health(self) -> Health:
        return Health(status="ok")

    async def chat(self, _req: ChatRequest):
        if False:  # pragma: no cover - async iterator marker
            yield Chunk(kind="final")
        return

    async def close(self) -> None:
        return None


def make_bridge() -> TuiBridge:
    return TuiBridge(engine=StubEngine(), cli_runner=NoRunner(), gateway_methods=frozenset())


def call(method: str, params: dict | None = None) -> dict:
    return asyncio.run(
        make_bridge().handle({"id": 1, "method": method, "params": params or {}})
    )


def write_config(path: Path, values: list[str]) -> None:
    path.write_text(json.dumps({"workspaces": values}), encoding="utf-8")
    path.chmod(0o600)


def test_workspace_methods_are_hidden_and_local():
    from muse_cli_bridge import tui_bridge

    expected = {
        "device.workspaces",
        "device.workspaces.add",
        "device.workspaces.remove",
    }
    assert expected <= set(tui_bridge.DEVICE_METHODS)
    assert expected <= tui_bridge.DEVICE_LOCAL
    assert not expected & set(tui_bridge.METHODS)


def test_list_returns_configured_roots(tmp_path, monkeypatch):
    first = tmp_path / "one"
    second = tmp_path / "two"
    first.mkdir()
    second.mkdir()
    config = tmp_path / "workspaces.json"
    write_config(config, [str(first), str(second)])
    monkeypatch.setattr(tools_mod, "_workspaces_config_path", lambda: config)

    frame = call("device.workspaces")
    assert frame == {"id": 1, "result": {"roots": [str(first), str(second)]}}


def test_list_defaults_to_cwd_without_config(tmp_path, monkeypatch):
    monkeypatch.setattr(tools_mod, "_workspaces_config_path", lambda: tmp_path / "missing.json")
    monkeypatch.chdir(tmp_path)
    assert call("device.workspaces")["result"] == {"roots": [str(tmp_path.resolve())]}


def test_add_validates_resolves_dedupes_and_persists(tmp_path, monkeypatch):
    first = tmp_path / "one"
    second = tmp_path / "second"
    first.mkdir()
    second.mkdir()
    config = tmp_path / "workspaces.json"
    write_config(config, [str(first)])
    monkeypatch.setattr(tools_mod, "_workspaces_config_path", lambda: config)

    frame = call("device.workspaces.add", {"path": str(second / ".." / "second")})
    assert frame["result"] == {"roots": [str(first), str(second.resolve())]}
    stored = json.loads(config.read_text(encoding="utf-8"))
    assert stored == {"workspaces": [str(first), str(second.resolve())]}
    assert config.stat().st_mode & 0o777 == 0o600

    # Adding the same (symlink-resolved) root again leaves the list unchanged.
    again = call("device.workspaces.add", {"path": str(second)})
    assert again["result"]["roots"] == frame["result"]["roots"]


def test_add_rejects_non_directory_with_fixed_error(tmp_path, monkeypatch):
    config = tmp_path / "workspaces.json"
    monkeypatch.setattr(tools_mod, "_workspaces_config_path", lambda: config)
    bad = tmp_path / "missing"

    frame = call("device.workspaces.add", {"path": str(bad)})
    assert frame == {"id": 1, "error": WORKSPACE_INVALID}
    assert str(bad) not in json.dumps(frame)
    assert SECRET not in json.dumps(frame)
    assert not config.exists()

    a_file = tmp_path / "file.txt"
    a_file.write_text("x", encoding="utf-8")
    assert call("device.workspaces.add", {"path": str(a_file)})["error"] == WORKSPACE_INVALID
    assert call("device.workspaces.add", {"path": None})["error"] == WORKSPACE_INVALID


def test_add_rejects_root_without_force_but_allows_explicit_force(tmp_path, monkeypatch):
    config = tmp_path / "workspaces.json"
    monkeypatch.setattr(tools_mod, "_workspaces_config_path", lambda: config)

    frame = call("device.workspaces.add", {"path": "/tmp/.."})
    assert frame["error"] == WORKSPACE_ROOT_FORBIDDEN
    assert not config.exists()

    forced = call("device.workspaces.add", {"path": "/", "force": True})
    assert forced["result"] == {"roots": ["/"]}


def test_insecure_config_is_a_fixed_error(tmp_path, monkeypatch):
    config = tmp_path / "workspaces.json"
    config.write_text(json.dumps({"workspaces": [str(tmp_path)]}), encoding="utf-8")
    config.chmod(0o644)
    monkeypatch.setattr(tools_mod, "_workspaces_config_path", lambda: config)
    assert call("device.workspaces.add", {"path": str(tmp_path)})["error"] == (
        WORKSPACE_CONFIG_INVALID
    )
    config.chmod(0o600)


def test_remove_updates_config_and_falls_back_to_cwd(tmp_path, monkeypatch):
    first = tmp_path / "one"
    second = tmp_path / "two"
    first.mkdir()
    second.mkdir()
    config = tmp_path / "workspaces.json"
    write_config(config, [str(first), str(second)])
    monkeypatch.setattr(tools_mod, "_workspaces_config_path", lambda: config)
    monkeypatch.chdir(tmp_path)

    frame = call("device.workspaces.remove", {"path": str(first)})
    assert frame["result"] == {"roots": [str(second)]}
    assert json.loads(config.read_text(encoding="utf-8")) == {
        "workspaces": [str(second)]
    }

    empty = call("device.workspaces.remove", {"path": str(second)})
    assert empty["result"] == {"roots": [str(tmp_path.resolve())]}
    assert not config.exists()
    assert call("device.workspaces.remove", {"path": str(second)})["result"] == {
        "roots": [str(tmp_path.resolve())]
    }


def test_workspace_errors_never_echo_the_path(tmp_path, monkeypatch):
    config = tmp_path / "workspaces.json"
    monkeypatch.setattr(tools_mod, "_workspaces_config_path", lambda: config)
    private = tmp_path / f"{SECRET}_dir"
    frame = call("device.workspaces.add", {"path": str(private)})
    assert SECRET not in json.dumps(frame)


# --- autostart ----------------------------------------------------------------


def test_build_unit_uses_installed_path_type_simple_and_roots():
    unit = build_unit("/usr/local/bin/muse-cli-bridge", ["/home/me/project", "/opt/other"])
    assert "Type=simple" in unit
    assert "Restart=always" in unit
    assert "OOMPolicy=continue" in unit
    assert "ExecStart=/usr/local/bin/muse-cli-bridge device daemon" in unit
    assert "--workspace /home/me/project" in unit
    assert "--workspace /opt/other" in unit
    assert "systemctl" not in unit
    with_tricky = build_unit("/opt/my bridge/muse-cli-bridge", ["/home/me/my project"])
    assert "ExecStart='/opt/my bridge/muse-cli-bridge' device daemon" in with_tricky
    assert "'/home/me/my project'" in with_tricky
    try:
        build_unit("", [])
    except AutostartError as exc:
        assert exc.code == "executable_not_found"
    else:  # pragma: no cover - defensive
        raise AssertionError("empty executable accepted")


def test_install_status_remove_with_tmp_xdg_config_home(tmp_path, monkeypatch):
    home = tmp_path / "xdg"
    monkeypatch.setenv("XDG_CONFIG_HOME", str(home))
    monkeypatch.delenv("MUSE_CLI_PYTHON", raising=False)
    exe = "/usr/local/bin/muse-cli-bridge"
    roots = [str(tmp_path / "project")]
    assert autostart.status() == {"installed": False, "enabled": False}

    result = autostart.install(executable=exe, roots=roots)
    unit = home / "systemd" / "user" / autostart.SERVICE_NAME
    assert result["installed"] is True and result["enabled"] is False
    assert unit.is_file()
    assert unit.stat().st_mode & 0o777 == 0o600
    text = unit.read_text(encoding="utf-8")
    assert f"ExecStart={exe} device daemon --workspace {roots[0]}" in text
    assert autostart.status() == {"installed": True, "enabled": False}

    wants = autostart.wanted_path()
    wants.parent.mkdir(parents=True, exist_ok=True)
    wants.symlink_to(unit)
    assert autostart.status() == {"installed": True, "enabled": True}
    assert SECRET not in json.dumps(autostart.status())

    assert autostart.remove() == {"removed": True}
    assert not unit.exists() and not wants.exists()
    assert autostart.status() == {"installed": False, "enabled": False}


def test_cli_autostart_prints_commands_but_does_not_run_them(
    capsys, monkeypatch, tmp_path
):
    home = tmp_path / "xdg"
    monkeypatch.setenv("XDG_CONFIG_HOME", str(home))
    monkeypatch.setattr(
        autostart, "find_executable", lambda: "/usr/local/bin/muse-cli-bridge", raising=False
    )
    monkeypatch.setattr(
        autostart, "_default_roots", lambda: [str(tmp_path)], raising=False
    )

    def no_shell(*_args: Any, **_kwargs: Any) -> None:
        raise AssertionError("autostart must not invoke systemctl or a shell")

    monkeypatch.setattr(os, "system", no_shell)
    monkeypatch.setattr(os, "execvp", no_shell)
    monkeypatch.setattr(cli.shutil, "which", lambda name: "/usr/local/bin/muse-cli-bridge")

    assert cli.main(["device", "autostart", "install"]) == 0
    captured = capsys.readouterr()
    assert '"installed": true' in captured.out
    for command in INSTALL_COMMANDS:
        assert command in captured.out
    assert "systemctl --user enable --now" in captured.out

    assert cli.main(["device", "autostart", "status", "--json"]) == 0
    status = json.loads(capsys.readouterr().out)
    assert status == {"installed": True, "enabled": False}

    assert cli.main(["device", "autostart", "remove"]) == 0
    assert "systemctl --user disable --now" in capsys.readouterr().out


def test_daemon_accepts_multiple_workspace_flags(monkeypatch):
    seen: list[Any] = []

    class FakeLink:
        async def run(self) -> None:
            return None

        async def close(self) -> None:
            return None

    def factory(workspace: Any, **_kwargs: Any) -> FakeLink:
        seen.append(workspace)
        return FakeLink()

    monkeypatch.setattr(cli, "_device_link_factory", factory, raising=False)
    assert cli.main(["device", "daemon", "--workspace", ".", "--workspace", ".."]) == 0
    assert seen == [[Path("."), Path("..")]]


def test_embedded_daemon_still_fails_soft_on_the_lock(monkeypatch):
    """Wave 1 lock from c3f16bc must stay intact: a live owner skips startup."""
    monkeypatch.setattr(
        "muse_cli_bridge.device.auth.DeviceAuth.status",
        lambda self: {"enrolled": True},
        raising=False,
    )
    monkeypatch.setattr(
        "muse_cli_bridge.device.auth.DeviceAuth.node_id",
        lambda self: "homelink-abc123",
        raising=False,
    )
    monkeypatch.setattr(
        "muse_cli_bridge.device.lock.DeviceDaemonLock.acquire", lambda self: False
    )
    assert bridge_main._prepare_device(None, None) is None  # type: ignore[arg-type]
