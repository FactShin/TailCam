"""Every error a client can get, with the HTTP status from docs/jarvis-contract.md."""

from __future__ import annotations

STATUS = {
    "bad_request": 400,
    "bad_offer": 400,
    "unauthorized": 401,
    "daily_limit_reached": 402,
    "forbidden_origin": 403,
    "not_found": 404,
    "session_active": 409,
    "internal": 500,
    "openai_rejected": 502,
    "openai_key_missing": 503,
    "openai_unreachable": 503,
}


class ApiError(Exception):
    def __init__(self, code: str, message: str) -> None:
        super().__init__(message)
        self.code = code
        self.message = message

    @property
    def status(self) -> int:
        return STATUS[self.code]
