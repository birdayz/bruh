"""The host's Claude subscription sign-in, made fit for task containers.

A guest never sees the refresh token: a refresh in a container would rotate it
and sign the host out. The host keeps a sanitized copy, `claudeAiOauth`
without the refresh token, at `CACHE_DIR/.credentials.json` (mode 0600), and
trials get `CACHE_DIR` bind-mounted read-only at `GUEST_DIR`; the bruh adapter
links the guest's `~/.claude/.credentials.json`, and the Claude Code adapter
(`subscription = true`) links `$CLAUDE_CONFIG_DIR/.credentials.json`, to it.
The host's real credentials file is never mounted.

`sync` brings the copy up to date. Access tokens live only hours and bruh's
provider refreshes minutes before expiry, too late for a trial that runs for
hours, so `sync` first refreshes the host's sign-in when it would expire
within `MIN_LIFETIME_MS` (the provider's request and compare-before-save).
`bench/tbench.py` runs it before the first trial and then every minute while
trials run (`keep_synced`), so a refresh on the host, by this or by any other
client, reaches every running trial: the copy is replaced by an atomic rename
inside the mounted directory, which a directory bind mount shows at once (a
single-file mount would keep showing the replaced file). Every sync holds one
lock file, so concurrent runs refresh once. Tokens are never printed, logged,
or put into an error message.
"""

from __future__ import annotations

import contextlib
import fcntl
import json
import os
import sys
import threading
import time
import urllib.error
import urllib.request
from pathlib import Path
from typing import Any, Callable

TOKEN_URL = "https://platform.claude.com/v1/oauth/token"
CLIENT_ID = "9d1c250a-e61b-44d9-88ed-5944d1962f5e"
USER_AGENT = "claude-cli/2.1.332 (external, cli)"
MIN_LIFETIME_MS = 2 * 60 * 60 * 1000
CACHE = Path(__file__).resolve().parents[1] / ".cache"
LOCK = CACHE / "claude-auth.lock"
CACHE_DIR = CACHE / "claude-auth"
GUEST_DIR = "/run/bruh-claude-auth"
FILE = ".credentials.json"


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


@contextlib.contextmanager
def _locked(lock: Path):
    lock.parent.mkdir(parents=True, exist_ok=True)
    with open(lock, "a") as held:
        fcntl.flock(held, fcntl.LOCK_EX)
        yield


def refresh_if_needed(path: Path, *, min_lifetime_ms: int = MIN_LIFETIME_MS,
                      refresh: Callable[[str], dict[str, Any]] = refresh_request,
                      lock: Path = LOCK) -> dict[str, Any]:
    """The sign-in's `claudeAiOauth`, refreshed first if it expires too soon."""
    with _locked(lock):
        return _refresh_locked(path, min_lifetime_ms, refresh)


def _refresh_locked(path: Path, min_lifetime_ms: int,
                    refresh: Callable[[str], dict[str, Any]]) -> dict[str, Any]:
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


def _sanitized(oauth: dict[str, Any]) -> str:
    oauth = dict(oauth)
    oauth.pop("refreshToken", None)
    oauth.pop("refreshTokenExpiresAt", None)
    return json.dumps({"claudeAiOauth": oauth})


def guest_text(path: Path, **kwargs: Any) -> str:
    """The guest's ~/.claude/.credentials.json: `claudeAiOauth` alone, no refresh token."""
    return _sanitized(refresh_if_needed(path, **kwargs))


def sync(path: Path, *, cache_dir: Path = CACHE_DIR, min_lifetime_ms: int = MIN_LIFETIME_MS,
         refresh: Callable[[str], dict[str, Any]] = refresh_request, lock: Path = LOCK) -> Path:
    """Refresh the host's sign-in if it expires soon, then update the sanitized copy."""
    with _locked(lock):
        text = _sanitized(_refresh_locked(path, min_lifetime_ms, refresh))
        cache_dir.mkdir(parents=True, exist_ok=True)
        os.chmod(cache_dir, 0o700)
        target = cache_dir / FILE
        try:
            if target.read_text() == text:
                return target
        except OSError:
            pass
        # Renamed inside the mounted directory: running trials see it at once.
        temporary = cache_dir / f".{FILE}.{os.getpid()}.tmp"
        fd = os.open(temporary, os.O_WRONLY | os.O_CREAT | os.O_TRUNC, 0o600)
        try:
            with os.fdopen(fd, "w") as file:
                file.write(text)
                file.flush()
                os.fsync(file.fileno())
            os.replace(temporary, target)
        except BaseException:
            temporary.unlink(missing_ok=True)
            raise
        return target


def host_path(get: Callable[[str], str | None] = os.environ.get) -> Path:
    """The host sign-in: `BRUH_CLAUDE_AUTH`, or the Claude CLI's own file."""
    return Path(get("BRUH_CLAUDE_AUTH") or default_path()).expanduser()


def mount(cache_dir: Path = CACHE_DIR) -> dict[str, Any]:
    """Harbor's agent-only mount of the sanitized copy's directory, read-only."""
    return {"type": "bind", "source": str(cache_dir), "target": GUEST_DIR, "read_only": True}


def keep_synced(path: Path, interval: float = 60.0) -> Callable[[], None]:
    """`sync` now (raising), then every `interval` seconds in a thread; returns stop."""
    sync(path)
    stop = threading.Event()

    def loop() -> None:
        while not stop.wait(interval):
            try:
                sync(path)
            except Exception as error:  # noqa: BLE001 - retried; errors carry no tokens
                print(f"tbench: Claude sign-in sync failed, retrying: {error}", file=sys.stderr)

    threading.Thread(target=loop, name="claude-auth-sync", daemon=True).start()
    return stop.set
