"""The host's Claude subscription sign-in, made fit to hand to a guest.

A guest gets the access token and never the refresh token: a refresh in a
container would rotate the refresh token and sign the host out. Access tokens
live only hours, so before handing one out the host refreshes it when it would
expire within `MIN_LIFETIME_MS`. bruh's provider refreshes only minutes before
expiry, too late for a trial that runs for hours, so the refresh is done here,
the same way and with the same compare-before-save. Trials in this checkout
serialize on a lock file, so concurrent trials refresh once. Tokens are never
printed, logged, or put into an error message.
"""

from __future__ import annotations

import fcntl
import json
import os
import time
import urllib.error
import urllib.request
from pathlib import Path
from typing import Any, Callable

TOKEN_URL = "https://platform.claude.com/v1/oauth/token"
CLIENT_ID = "9d1c250a-e61b-44d9-88ed-5944d1962f5e"
USER_AGENT = "claude-cli/2.1.332 (external, cli)"
MIN_LIFETIME_MS = 2 * 60 * 60 * 1000
LOCK = Path(__file__).resolve().parents[1] / ".cache" / "claude-auth.lock"


def default_path() -> Path:
    """The Claude CLI's credentials file."""
    return Path.home() / ".claude" / ".credentials.json"


def _now_ms() -> int:
    return int(time.time() * 1000)


def refresh_request(refresh_token: str) -> dict[str, Any]:
    """POST the refresh grant; the response's JSON. Errors carry the status only."""
    body = json.dumps({"grant_type": "refresh_token", "client_id": CLIENT_ID,
                       "refresh_token": refresh_token}).encode()
    request = urllib.request.Request(TOKEN_URL, data=body, method="POST", headers={
        "content-type": "application/json", "user-agent": USER_AGENT})
    try:
        with urllib.request.urlopen(request, timeout=60) as response:
            return json.loads(response.read(64 * 1024))
    except urllib.error.HTTPError as error:
        # The body can echo the submitted token: keep the status only.
        raise RuntimeError(f"Claude token refresh failed: HTTP {error.code}; "
                           "sign in with claude on the host") from None
    except (urllib.error.URLError, TimeoutError, ValueError) as error:
        raise RuntimeError(f"Claude token refresh failed: {type(error).__name__}") from None


def _oauth(path: Path) -> tuple[dict[str, Any], dict[str, Any]]:
    data = json.loads(path.read_text())
    oauth = data.get("claudeAiOauth") if isinstance(data, dict) else None
    if not isinstance(oauth, dict) or not oauth.get("accessToken"):
        raise ValueError(f"{path}: no Claude subscription access token; sign in with claude on the host")
    return data, oauth


def _save(path: Path, previous: dict[str, Any], fresh: dict[str, Any]) -> None:
    """Write `fresh` over the sign-in, unless it changed since it was read."""
    data, oauth = _oauth(path)
    if any(oauth.get(k) != previous.get(k) for k in ("accessToken", "refreshToken", "expiresAt")):
        raise RuntimeError(f"{path}: the Claude sign-in changed while refreshing; retry")
    oauth.update(fresh)
    temporary = path.with_name(f".claude-bench-{os.getpid()}-{_now_ms()}.tmp")
    fd = os.open(temporary, os.O_WRONLY | os.O_CREAT | os.O_EXCL, 0o600)
    try:
        with os.fdopen(fd, "w") as file:
            json.dump(data, file, indent=2)
            file.flush()
            os.fsync(file.fileno())
        os.replace(temporary, path)
    except BaseException:
        temporary.unlink(missing_ok=True)
        raise


def refresh_if_needed(path: Path, *, min_lifetime_ms: int = MIN_LIFETIME_MS,
                      refresh: Callable[[str], dict[str, Any]] = refresh_request,
                      lock: Path = LOCK) -> dict[str, Any]:
    """The sign-in's `claudeAiOauth`, refreshed first if it expires too soon."""
    lock.parent.mkdir(parents=True, exist_ok=True)
    with open(lock, "a") as held:
        fcntl.flock(held, fcntl.LOCK_EX)
        _, oauth = _oauth(path)
        expires = oauth.get("expiresAt")
        if not isinstance(expires, int) or expires - _now_ms() >= min_lifetime_ms:
            return oauth
        token = oauth.get("refreshToken")
        if not token:
            raise ValueError(f"{path}: the Claude access token expires soon and there is no "
                             "refresh token; sign in with claude on the host")
        response = refresh(token)
        access = response.get("access_token")
        if not isinstance(access, str) or not access.strip():
            raise RuntimeError("Claude token refresh: the response has no access token")
        lifetime = response.get("expires_in", 3600)
        if not isinstance(lifetime, int) or lifetime <= 0:
            raise RuntimeError("Claude token refresh: invalid expiry")
        fresh: dict[str, Any] = {"accessToken": access, "expiresAt": _now_ms() + lifetime * 1000}
        rotated = response.get("refresh_token")
        if rotated is not None:
            if not isinstance(rotated, str) or not rotated.strip():
                raise RuntimeError("Claude token refresh: invalid refresh token in the response")
            fresh["refreshToken"] = rotated
        _save(path, oauth, fresh)
        return {**oauth, **fresh}


def guest_text(path: Path, **kwargs: Any) -> str:
    """The guest's ~/.claude/.credentials.json: `claudeAiOauth` alone, no refresh token."""
    oauth = dict(refresh_if_needed(path, **kwargs))
    oauth.pop("refreshToken", None)
    oauth.pop("refreshTokenExpiresAt", None)
    return json.dumps({"claudeAiOauth": oauth})
