"""A small client for the Jeeves HTTP API."""

from __future__ import annotations

from typing import Any

import aiohttp

from .const import REQUEST_TIMEOUT


class JeevesError(Exception):
    """Jeeves could not be reached or answered with an error."""


class JeevesAuthError(JeevesError):
    """The token was refused."""


class JeevesClient:
    """Calls `/api/ask` and `/api/confirmations` with an API token."""

    def __init__(self, session: aiohttp.ClientSession, url: str, token: str) -> None:
        self._session = session
        self._url = url.rstrip("/")
        self._headers = {"Authorization": f"Bearer {token}"}

    async def _request(
        self, method: str, path: str, body: dict[str, Any] | None = None
    ) -> tuple[int, dict[str, Any]]:
        try:
            async with self._session.request(
                method,
                f"{self._url}{path}",
                json=body,
                headers=self._headers,
                timeout=aiohttp.ClientTimeout(total=REQUEST_TIMEOUT),
            ) as resp:
                if resp.status == 401:
                    raise JeevesAuthError("Jeeves refused the API token")
                try:
                    data = await resp.json(content_type=None)
                except ValueError:
                    data = {}
                return resp.status, data if isinstance(data, dict) else {}
        except (aiohttp.ClientError, TimeoutError) as err:
            raise JeevesError(f"Jeeves is not reachable: {err}") from err

    async def check(self) -> None:
        """Checks the URL and token (lists pending confirmations)."""
        status, _ = await self._request("GET", "/api/confirmations")
        if status != 200:
            raise JeevesError(f"Jeeves answered HTTP {status}")

    async def ask(self, prompt: str, conversation: str) -> dict[str, Any]:
        """Asks Jeeves; returns the reply ({status, text, confirmation?})."""
        status, data = await self._request(
            "POST",
            "/api/ask",
            {"prompt": prompt, "conversation": conversation, "voice": True},
        )
        if status != 200:
            raise JeevesError(data.get("error") or f"HTTP {status}")
        return data

    async def answer(self, confirmation_id: int, allow: bool) -> dict[str, Any]:
        """Answers a confirmation; returns the job's next step."""
        status, data = await self._request(
            "POST", f"/api/confirmations/{confirmation_id}", {"allow": allow}
        )
        if status == 404:
            return {
                "status": "expired",
                "text": data.get("text")
                or "That confirmation was already answered or has expired.",
            }
        if status != 200:
            raise JeevesError(data.get("error") or f"HTTP {status}")
        return data
