"""Discovery of already-existing credential files.

Only file metadata is inspected: contents are never read and never logged.
"""

from __future__ import annotations

import logging
import os
import stat
from dataclasses import dataclass
from pathlib import Path

log = logging.getLogger(__name__)

# <project>/src/muse_cli_bridge/auth.py -> <project>
_PROJECT_ROOT = Path(__file__).resolve().parents[2]

# The optional CDP engine reuses a separate muse-bridge checkout. Support the
# standalone sibling layout first, then the old merged layout where this
# project lived inside the muse-bridge repository.
_CDP_DATA_DIRS = (
    _PROJECT_ROOT.parent / "muse-bridge" / "data",
    _PROJECT_ROOT.parent / "data",
)
_CDP_DATA_DIR = next((d for d in _CDP_DATA_DIRS if d.is_dir()), _CDP_DATA_DIRS[0])

# key, env override, default credential file, child appended to an env override.
# The CDP override names a *data directory*, so its credential file is
# <dir>/accounts.json -- the same shape as the default. The other two overrides
# name the credential file directly.
_PATH_SPECS: tuple[tuple[str, str, Path, str | None], ...] = (
    (
        "official",
        "MUSE_CLI_BRIDGE_AUTH_PATH",
        Path.home() / ".config" / "muse" / "auth.json",
        None,
    ),
    (
        "noise",
        "MUSE_CLI_BRIDGE_COOKIE_PATH",
        Path.home() / ".config" / "muse-cli" / "cookies.txt",
        None,
    ),
    (
        "cdp",
        "MUSE_CLI_BRIDGE_CDP_DATA_DIR",
        _CDP_DATA_DIR / "accounts.json",
        "accounts.json",
    ),
)


@dataclass(frozen=True)
class Credential:
    """Location and permission state of a credential file."""

    path: Path
    present: bool
    mode_ok: bool


def discover_credentials() -> dict[str, Credential]:
    """Report presence and permission state of the three known credentials.

    ``stat()`` is called only for files that exist. File contents are never
    opened, so no token, cookie or secret can leak through this function.
    """
    found: dict[str, Credential] = {}
    for key, env_var, default, child in _PATH_SPECS:
        override = os.environ.get(env_var)
        if override:
            base = Path(override).expanduser()
            path = base / child if child else base
        else:
            path = default

        present = path.exists()
        mode_ok = False
        if present:
            st = path.stat()
            mode_ok = stat.S_IMODE(st.st_mode) == 0o600
            if not mode_ok:
                # Path and mode only -- never the file's contents.
                log.warning(
                    "credential file %s has mode %o, expected 0600",
                    path,
                    stat.S_IMODE(st.st_mode),
                )

        found[key] = Credential(path=path, present=present, mode_ok=mode_ok)
    return found
