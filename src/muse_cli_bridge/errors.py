"""Typed bridge errors carrying the HTTP status adapters should map to."""

from __future__ import annotations


class BridgeError(Exception):
    """Base class for all bridge errors."""

    status_code: int = 500

    def __init__(self, message: str = "", *, status_code: int | None = None) -> None:
        super().__init__(message)
        self.status_code = status_code if status_code is not None else type(self).status_code


class MissingAuth(BridgeError):
    """No usable credential for the requested engine."""

    status_code: int = 401


class EngineUnavailable(BridgeError):
    """The selected engine cannot serve the request right now."""

    status_code: int = 503
