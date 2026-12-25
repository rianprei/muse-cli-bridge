"""Real Muse device/link protocol client.

This package turns the personal Muse agent into a local code/shell executor:

* :mod:`~muse_cli_bridge.device.auth` enrols this PC (SDK token -> OTP -> device
  token pair -> VM credentials) and stores only tokens/ids on disk.
* :mod:`~muse_cli_bridge.device.link` connects over Noise XX to the device
  gateway, registers ``link.register`` and services ``link.invoke`` calls.
* :mod:`~muse_cli_bridge.device.tools` implements the allowlisted local tools
  with path containment, approvals and an audit log.

No module here logs a credential, a tool argument or a tool result value.
"""

from __future__ import annotations

from .auth import AuthError, DeviceAuth
from .link import DeviceLink, LinkError
from .tools import DEFAULT_COMMANDS, DeviceTools, ToolError

__all__ = [
    "AuthError",
    "DEFAULT_COMMANDS",
    "DeviceAuth",
    "DeviceLink",
    "DeviceTools",
    "LinkError",
    "ToolError",
]
