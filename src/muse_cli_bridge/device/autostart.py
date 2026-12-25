"""Manage the optional systemd --user unit for the headless device daemon.

The pro TUI embeds the device daemon in its own bridge child, so autostart is a
*choice* for a machine that wants the link up without a TUI. The 0600 pid/node
lock in ``device/lock.py`` is unchanged: a second registration fails soft, so an
autostarted daemon and an open TUI can never both register the same node id.

This module only writes/removes files. It never invokes ``systemctl``: the CLI
prints the two commands the user must run. No token, cookie or approval value is
read, written or returned here.
"""

from __future__ import annotations

import os
import shlex
import shutil
from pathlib import Path
from typing import Any

SERVICE_NAME = "muse-cli-bridge.service"
_WANTS_DIR = "default.target.wants"

UNIT_TEMPLATE = """[Unit]
Description=Muse CLI Bridge headless device daemon
After=network-online.target
Wants=network-online.target

[Service]
Type=simple
ExecStart={exec_start}
Restart=always
RestartSec=5
# Commands run by the daemon share its cgroup: an OOM-killed job must not stop it.
OOMPolicy=continue

[Install]
WantedBy=default.target
"""

INSTALL_COMMANDS: tuple[str, ...] = (
    "systemctl --user daemon-reload",
    f"systemctl --user enable --now {SERVICE_NAME}",
)
REMOVE_COMMANDS: tuple[str, ...] = (
    f"systemctl --user disable --now {SERVICE_NAME}",
    "systemctl --user daemon-reload",
)


class AutostartError(RuntimeError):
    """A fixed, content-free autostart failure (code only, never a path)."""

    def __init__(self, code: str) -> None:
        super().__init__(code)
        self.code = code


def config_home() -> Path:
    """XDG user config dir (tests redirect it to a tmp dir)."""
    override = os.environ.get("XDG_CONFIG_HOME")
    if override and Path(override).is_absolute():
        return Path(override)
    return Path.home() / ".config"


def unit_path() -> Path:
    return config_home() / "systemd" / "user" / SERVICE_NAME


def wanted_path() -> Path:
    return config_home() / "systemd" / "user" / _WANTS_DIR / SERVICE_NAME


def find_executable() -> str:
    """Resolve the installed console script; never fall back to a shell."""
    found = shutil.which("muse-cli-bridge")
    if not found:
        raise AutostartError("executable_not_found")
    return found


def build_unit(executable: str, roots: list[str] | tuple[str, ...]) -> str:
    """Render the unit with a shell-quoted argv and the pinned workspace roots."""
    if not isinstance(executable, str) or not executable.strip():
        raise AutostartError("executable_not_found")
    argv = [executable, "device", "daemon"]
    for root in roots:
        if not isinstance(root, str) or not root.strip():
            raise AutostartError("invalid_workspace_root")
        argv.extend(["--workspace", root.strip()])
    return UNIT_TEMPLATE.format(exec_start=" ".join(shlex.quote(part) for part in argv))


def _default_roots() -> list[str]:
    from .tools import load_workspace_roots

    return [str(path) for path in load_workspace_roots()]


def install(
    *,
    executable: str | None = None,
    roots: list[str] | tuple[str, ...] | None = None,
) -> dict[str, Any]:
    """Write the user unit with the current workspace roots (0600)."""
    exe = executable if executable is not None else find_executable()
    chosen = tuple(roots) if roots is not None else tuple(_default_roots())
    target = unit_path()
    try:
        target.parent.mkdir(parents=True, exist_ok=True, mode=0o700)
        fd = os.open(target, os.O_WRONLY | os.O_CREAT | os.O_TRUNC, 0o600)
        try:
            os.fchmod(fd, 0o600)
            payload = build_unit(exe, chosen)
            os.write(fd, payload.encode("utf-8"))
            os.fsync(fd)
        finally:
            os.close(fd)
    except (OSError, ValueError):
        raise AutostartError("unit_write_failed") from None
    return {"installed": True, "enabled": wanted_path().exists(), "unit": str(target)}


def status() -> dict[str, Any]:
    """Report file state only; never read the unit body or a credential."""
    return {
        "installed": unit_path().is_file(),
        "enabled": wanted_path().is_file() or wanted_path().is_symlink(),
    }


def remove() -> dict[str, Any]:
    """Remove the unit and its enable symlink; absence is success."""
    for path in (unit_path(), wanted_path()):
        if not (path.exists() or path.is_symlink()):
            continue
        try:
            path.unlink()
        except OSError:
            raise AutostartError("unit_remove_failed") from None
    return {"removed": True}


__all__ = [
    "INSTALL_COMMANDS",
    "REMOVE_COMMANDS",
    "SERVICE_NAME",
    "AutostartError",
    "build_unit",
    "config_home",
    "find_executable",
    "install",
    "remove",
    "status",
    "unit_path",
    "wanted_path",
]
