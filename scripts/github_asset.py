#!/usr/bin/env python3
"""Verified multi-route downloader and content-addressed cache for pinned GitHub assets.

Only official GitHub HTTPS hosts are allowed. Downloads verify pinned SHA-256 digests
and size bounds on both cache hits and network transfers:
  1. Verified content-addressed disk cache (when cache_dir is configured).
  2. Authenticated GitHub API route (using GITHUB_TOKEN when available).
  3. Cache-busted public HTTPS retries (`?steve_ci=<nonce>`, without Authorization)
     separated by exponential backoff.

Redirect URLs and credentials are never included in error diagnostics.
"""
import hashlib
import http.client
import io
import json
import os
from pathlib import Path
import shutil
import ssl
import stat
import tempfile
import time
import urllib.error
import urllib.parse
import urllib.request
import uuid

CHUNK_BYTES = 64 * 1024
DEFAULT_MAX_BYTES = 128 * 1024 * 1024
API_METADATA_MAX_BYTES = 4 * 1024 * 1024
SOCKET_TIMEOUT_SECONDS = 20
DOWNLOAD_TIMEOUT_SECONDS = 90
DEFAULT_PUBLIC_ATTEMPTS = 2
BACKOFF_INITIAL_SECONDS = 2.0
BACKOFF_MULTIPLIER = 2.0
BACKOFF_MAX_SECONDS = 16.0
MAX_REDIRECTIONS = 5
MAX_REDIRECT_REPEATS = 2
DEFAULT_USER_AGENT = "Steve-CI-asset/1"
GITHUB_API_VERSION = "2022-11-28"
ENV_GITHUB_TOKEN = "GITHUB_TOKEN"
ENV_TOOL_CACHE_DIR = "STEVE_CI_TOOL_CACHE"

_HEX_DIGITS = frozenset("0123456789abcdef")


class DownloadError(ValueError):
    """Raised when a pinned GitHub asset fails validation, security checks, or all routes."""


def validate_sha256(value):
    if not isinstance(value, str) or len(value) != 64 or any(c not in _HEX_DIGITS for c in value):
        raise DownloadError("pinned SHA256 must be 64 lowercase hexadecimal characters")
    return value


def validate_github_url(value):
    url = urllib.parse.urlsplit(value)
    try:
        valid_port = url.port in (None, 443)
    except ValueError:
        valid_port = False
    host = url.hostname or ""
    if (
        url.scheme != "https"
        or url.username
        or url.password
        or url.fragment
        or not valid_port
        or any(c.isspace() or ord(c) < 32 for c in value)
        or not (
            host in ("api.github.com", "github.com")
            or (host.endswith(".githubusercontent.com") and len(host) > len(".githubusercontent.com"))
        )
    ):
        raise DownloadError("download redirected outside the permitted GitHub HTTPS hosts")
    return host


class GitHubRedirect(urllib.request.HTTPRedirectHandler):
    max_redirections = MAX_REDIRECTIONS
    max_repeats = MAX_REDIRECT_REPEATS

    def redirect_request(self, req, fp, code, msg, headers, newurl):
        host = validate_github_url(newurl)
        result = super().redirect_request(req, fp, code, msg, headers, newurl)
        if result is not None and host != "api.github.com":
            # urllib copies ordinary request headers on redirects, including Authorization.
            for group in (result.headers, result.unredirected_hdrs):
                for name in list(group):
                    if name.lower() == "authorization":
                        del group[name]
        return result


def build_opener():
    return urllib.request.build_opener(
        GitHubRedirect(),
        urllib.request.HTTPSHandler(context=ssl.create_default_context()),
    )


def with_cache_buster(url, nonce_value):
    parts = urllib.parse.urlsplit(url)
    query = urllib.parse.parse_qsl(parts.query, keep_blank_values=True)
    query.append(("steve_ci", nonce_value))
    return urllib.parse.urlunsplit(parts._replace(query=urllib.parse.urlencode(query)))


def _clean_path_segments(path):
    raw = path.lstrip("/")
    if not raw:
        return None
    parts = raw.split("/")
    if any(not part or part in (".", "..") for part in parts):
        return None
    return parts


def _parse_release_download_url(url):
    parsed = urllib.parse.urlsplit(url)
    if parsed.hostname != "github.com" or parsed.query or parsed.fragment:
        return None
    parts = _clean_path_segments(parsed.path)
    if parts is None or len(parts) != 6 or parts[2] != "releases" or parts[3] != "download":
        return None
    owner, repo, _, _, tag, encoded_name = parts
    return owner, repo, tag, urllib.parse.unquote(encoded_name)


def _parse_raw_github_url(url):
    parsed = urllib.parse.urlsplit(url)
    if parsed.hostname != "raw.githubusercontent.com" or parsed.query or parsed.fragment:
        return None
    parts = _clean_path_segments(parsed.path)
    if parts is None:
        return None
    if len(parts) >= 6 and parts[2] == "refs" and parts[3] in ("heads", "tags"):
        return parts[0], parts[1], "/".join(parts[2:5]), "/".join(parts[5:])
    if len(parts) >= 4:
        return parts[0], parts[1], parts[2], "/".join(parts[3:])
    return None


def _stream_response(response, output, *, deadline, now, size, max_bytes, sha=None):
    validate_github_url(response.geturl())
    if getattr(response, "status", None) != 200:
        raise DownloadError("unexpected HTTP response status")
    length = response.headers.get("Content-Length")
    if length is not None:
        if not (isinstance(length, str) and length.isascii() and length.isdigit()):
            raise DownloadError(
                "Content-Length differs from the pinned asset size"
                if size is not None
                else "invalid Content-Length header"
            )
        declared = int(length)
        if size is not None and declared != size:
            raise DownloadError("Content-Length differs from the pinned asset size")
        if size is None and max_bytes is not None and declared > max_bytes:
            raise DownloadError("Content-Length exceeds the allowed asset size")
    encoding = response.headers.get("Content-Encoding", "identity")
    if (encoding or "identity").lower() != "identity":
        raise DownloadError("unexpected HTTP content encoding")
    read_chunk = getattr(response, "read1", response.read)
    total = 0
    while True:
        if now() > deadline:
            raise DownloadError("download exceeded its time limit")
        # read1 returns after a buffered/socket read, so slow streaming cannot
        # indefinitely hide the overall deadline inside a full-block read.
        block = read_chunk(CHUNK_BYTES)
        if not block:
            break
        total += len(block)
        if size is not None and total > size:
            raise DownloadError("download exceeds the pinned asset size")
        if size is None and max_bytes is not None and total > max_bytes:
            raise DownloadError("download exceeds the allowed asset size")
        if sha is not None:
            sha.update(block)
        output.write(block)
    return total


def _resolve_release_asset_id(
    opener,
    *,
    owner,
    repo,
    tag,
    asset_name,
    token,
    user_agent,
    socket_timeout,
    deadline,
    now,
):
    metadata_url = f"https://api.github.com/repos/{owner}/{repo}/releases/tags/{tag}"
    validate_github_url(metadata_url)
    headers = {
        "Accept": "application/vnd.github+json",
        "X-GitHub-Api-Version": GITHUB_API_VERSION,
        "User-Agent": user_agent,
    }
    if token:
        headers["Authorization"] = "Bearer " + token
    request = urllib.request.Request(metadata_url, headers=headers)
    buf = io.BytesIO()
    with opener.open(request, timeout=socket_timeout) as response:
        _stream_response(
            response,
            buf,
            deadline=deadline,
            now=now,
            size=None,
            max_bytes=API_METADATA_MAX_BYTES,
        )
    payload = json.loads(buf.getvalue().decode("utf-8"))
    assets = payload.get("assets") if isinstance(payload, dict) else None
    if not isinstance(assets, list):
        raise DownloadError("release metadata missing assets list")
    for entry in assets:
        if isinstance(entry, dict) and entry.get("name") == asset_name:
            resolved_id = entry.get("id")
            if type(resolved_id) is int and resolved_id > 0:
                return resolved_id
    raise DownloadError("release metadata missing pinned asset")


def _cache_location(cache_dir, sha256):
    raw = str(cache_dir)
    if any(c in raw for c in "\r\n\0"):
        raise DownloadError("tool cache directory cannot contain line breaks or NUL")
    cache_root = Path(raw).expanduser()
    if os.path.lexists(cache_root):
        st = cache_root.lstat()
        if not stat.S_ISDIR(st.st_mode):
            raise DownloadError("tool cache directory must be a real directory, not a symlink")
    return cache_root, cache_root / sha256


def _try_read_cache(cache_entry, destination, *, sha256, size, max_bytes):
    if not os.path.lexists(cache_entry):
        return False
    try:
        st = cache_entry.lstat()
    except OSError:
        return False
    if not stat.S_ISREG(st.st_mode):
        return False
    flags = os.O_RDONLY | getattr(os, "O_NOFOLLOW", 0)
    try:
        fd = os.open(cache_entry, flags)
    except OSError:
        return False
    total = 0
    sha = hashlib.sha256()
    oversized = False
    try:
        with os.fdopen(fd, "rb") as source, destination.open("wb") as output:
            while True:
                block = source.read(CHUNK_BYTES)
                if not block:
                    break
                total += len(block)
                if (size is not None and total > size) or (
                    size is None and max_bytes is not None and total > max_bytes
                ):
                    oversized = True
                    break
                sha.update(block)
                output.write(block)
        if not oversized and (size is None or total == size) and sha.hexdigest() == sha256:
            return True
    except OSError:
        pass
    destination.unlink(missing_ok=True)
    try:
        cache_entry.unlink(missing_ok=True)
    except OSError:
        pass
    return False


def _populate_cache(cache_root, cache_entry, source_path):
    cache_root.mkdir(parents=True, exist_ok=True)
    if not stat.S_ISDIR(cache_root.lstat().st_mode):
        raise DownloadError("tool cache directory must be a real directory, not a symlink")
    tmp_path = None
    try:
        with tempfile.NamedTemporaryFile(dir=cache_root, prefix=".tmp-", delete=False) as tmp:
            tmp_path = Path(tmp.name)
            with source_path.open("rb") as source:
                shutil.copyfileobj(source, tmp, CHUNK_BYTES)
            tmp.flush()
        tmp_path.chmod(0o644)
        os.replace(tmp_path, cache_entry)
        tmp_path = None
    finally:
        if tmp_path is not None:
            tmp_path.unlink(missing_ok=True)


def _download_single(
    opener,
    url,
    destination,
    *,
    headers,
    sha256,
    size,
    max_bytes,
    socket_timeout,
    deadline,
    now,
):
    validate_github_url(url)
    sha = hashlib.sha256()
    request = urllib.request.Request(url, headers=headers)
    with opener.open(request, timeout=socket_timeout) as response:
        with destination.open("wb") as output:
            total = _stream_response(
                response,
                output,
                deadline=deadline,
                now=now,
                size=size,
                max_bytes=max_bytes,
                sha=sha,
            )
    if size is not None and total != size:
        raise DownloadError("download size or SHA256 differs from the pinned asset")
    if sha.hexdigest() != sha256:
        raise DownloadError(
            "download size or SHA256 differs from the pinned asset"
            if size is not None
            else "download SHA256 differs from the pinned asset"
        )


def download_to_path(
    url,
    destination,
    *,
    sha256,
    size=None,
    max_bytes=DEFAULT_MAX_BYTES,
    asset_id=None,
    token=None,
    cache_dir=None,
    opener=None,
    nonce=None,
    now=None,
    sleep=None,
    user_agent=DEFAULT_USER_AGENT,
    label="GitHub asset",
    socket_timeout=SOCKET_TIMEOUT_SECONDS,
    download_timeout=DOWNLOAD_TIMEOUT_SECONDS,
    public_attempts=DEFAULT_PUBLIC_ATTEMPTS,
    backoff_initial=BACKOFF_INITIAL_SECONDS,
    backoff_multiplier=BACKOFF_MULTIPLIER,
    backoff_max=BACKOFF_MAX_SECONDS,
):
    """Download a verified GitHub asset into `destination` and return the winning route name."""
    validate_sha256(sha256)
    validate_github_url(url)
    if size is not None and (type(size) is not int or size <= 0):
        raise DownloadError("pinned asset size must be a positive integer")
    if max_bytes is not None and (type(max_bytes) is not int or max_bytes <= 0):
        raise DownloadError("max_bytes must be a positive integer")
    if asset_id is not None and (type(asset_id) is not int or asset_id <= 0):
        raise DownloadError("asset_id must be a positive integer")
    if type(public_attempts) is not int or public_attempts < 1:
        raise DownloadError("public_attempts must be at least 1")

    token = token or None
    if token is not None and any(c in token for c in "\r\n\0"):
        raise DownloadError("GITHUB_TOKEN cannot contain line breaks or NUL")
    cache_dir = cache_dir or None
    destination = Path(destination)

    cache_root, cache_entry = (None, None)
    if cache_dir is not None:
        cache_root, cache_entry = _cache_location(cache_dir, sha256)
        if _try_read_cache(cache_entry, destination, sha256=sha256, size=size, max_bytes=max_bytes):
            return "cache"

    opener = opener or build_opener()
    nonce = nonce or (lambda: uuid.uuid4().hex)
    now = now or time.monotonic
    sleep = sleep or time.sleep

    release_info = _parse_release_download_url(url)
    raw_info = None if release_info is not None else _parse_raw_github_url(url)
    if asset_id is not None and release_info is None:
        raise DownloadError("asset_id requires a GitHub release download URL")

    routes = []
    if release_info is not None:
        owner, repo, tag, asset_name = release_info

        def fetch_release_api(deadline):
            resolved_id = asset_id
            if resolved_id is None:
                resolved_id = _resolve_release_asset_id(
                    opener,
                    owner=owner,
                    repo=repo,
                    tag=tag,
                    asset_name=asset_name,
                    token=token,
                    user_agent=user_agent,
                    socket_timeout=socket_timeout,
                    deadline=deadline,
                    now=now,
                )
            api_url = f"https://api.github.com/repos/{owner}/{repo}/releases/assets/{resolved_id}"
            headers = {"Accept": "application/octet-stream", "User-Agent": user_agent}
            if token:
                headers["Authorization"] = "Bearer " + token
            _download_single(
                opener,
                api_url,
                destination,
                headers=headers,
                sha256=sha256,
                size=size,
                max_bytes=max_bytes,
                socket_timeout=socket_timeout,
                deadline=deadline,
                now=now,
            )

        routes.append(("API", fetch_release_api))
    elif raw_info is not None:
        owner, repo, ref, file_path = raw_info

        def fetch_raw_api(deadline):
            encoded_ref = urllib.parse.quote(ref, safe="/")
            api_url = f"https://api.github.com/repos/{owner}/{repo}/contents/{file_path}?ref={encoded_ref}"
            headers = {
                "Accept": "application/vnd.github.raw+json",
                "X-GitHub-Api-Version": GITHUB_API_VERSION,
                "User-Agent": user_agent,
            }
            if token:
                headers["Authorization"] = "Bearer " + token
            _download_single(
                opener,
                api_url,
                destination,
                headers=headers,
                sha256=sha256,
                size=size,
                max_bytes=max_bytes,
                socket_timeout=socket_timeout,
                deadline=deadline,
                now=now,
            )

        routes.append(("API", fetch_raw_api))

    public_count = public_attempts if routes else public_attempts + 1
    for attempt in range(1, public_count + 1):
        def fetch_public(deadline):
            public_url = with_cache_buster(url, nonce())
            headers = {"Accept": "application/octet-stream", "User-Agent": user_agent}
            _download_single(
                opener,
                public_url,
                destination,
                headers=headers,
                sha256=sha256,
                size=size,
                max_bytes=max_bytes,
                socket_timeout=socket_timeout,
                deadline=deadline,
                now=now,
            )

        routes.append((f"public-{attempt}", fetch_public))

    errors = []
    winning_route = None
    for index, (route, fetch) in enumerate(routes):
        deadline = now() + download_timeout
        try:
            fetch(deadline)
            winning_route = route
            break
        except urllib.error.HTTPError as error:
            reason = f"HTTP {error.code}"
            error.close()
        except DownloadError as error:
            reason = str(error)
        except (OSError, urllib.error.URLError, http.client.HTTPException, ValueError, json.JSONDecodeError):
            reason = "network/TLS or download I/O failed"
        # Never print an exception's URL: redirects can contain signed query credentials.
        destination.unlink(missing_ok=True)
        errors.append(f"{route}: {reason}")
        if index + 1 < len(routes):
            delay = min(backoff_initial * (backoff_multiplier ** index), backoff_max)
            if delay > 0:
                sleep(delay)
    if winning_route is None:
        raise DownloadError(f"{label} download failed ({'; '.join(errors)})")
    if cache_root is not None:
        _populate_cache(cache_root, cache_entry, destination)
    return winning_route


def download_bytes(url, *, sha256, **kwargs):
    """Download a verified GitHub asset and return `(bytes, route)`."""
    with tempfile.TemporaryDirectory(prefix="steve-asset-") as tmp:
        destination = Path(tmp) / "asset"
        route = download_to_path(url, destination, sha256=sha256, **kwargs)
        return destination.read_bytes(), route
