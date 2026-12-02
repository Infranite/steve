#!/usr/bin/env python3
"""Resilient GitHub Actions artifact downloader with independent timeout, low-speed abort, and retry.

Replaces unguarded `actions/download-artifact` calls for multi-GB test archives so a throttled
or stalled Azure Blob Storage edge fails fast and retries on a fresh SAS URL instead of burning
a 45-minute test shard.

Security and integrity invariants:
- Only HTTPS URLs on the GitHub API host (`api.github.com` or `GITHUB_API_URL`),
  `*.githubusercontent.com`, and `*.blob.core.windows.net` are permitted.
- `Authorization` is stripped on every redirect away from the GitHub API host.
- Redirect URLs and SAS query parameters are never printed in logs or errors.
- Downloaded ZIPs verify `Content-Length`, SHA-256 `digest` (when reported by GitHub),
  safe relative member paths (no `..`, no absolute paths, no symlinks), and expected file presence.
"""
from __future__ import annotations

import argparse
from collections import deque
from dataclasses import dataclass
from enum import Enum
import hashlib
import http.client
import json
import os
from pathlib import Path, PurePosixPath
import shutil
import ssl
import stat
import sys
import tempfile
import time
from typing import Callable, Mapping, Sequence, TextIO
import urllib.error
import urllib.parse
import urllib.request
import zipfile

# Three attempts tolerate two degraded/throttled Azure Blob edges while keeping worst-case
# wall-clock bounded (~12m15s max < 15m step timeout).
DEFAULT_MAX_ATTEMPTS = 3
# Four minutes per attempt gives >3x headroom for a 2-3 GiB archive at healthy speeds while
# preventing any single stalled transfer from consuming the test budget.
DEFAULT_ATTEMPT_TIMEOUT_SECONDS = 240.0
# Individual socket read timeout to catch silent TCP hangs promptly.
DEFAULT_SOCKET_TIMEOUT_SECONDS = 30.0
# Sustained throughput below 5 MiB/s over a 30-second rolling window indicates a degraded edge
# (would take >10 minutes for a 3 GiB archive; healthy runners see 30-200 MiB/s).
DEFAULT_LOW_SPEED_BYTES_PER_SEC = 5 * 1024 * 1024
DEFAULT_LOW_SPEED_WINDOW_SECONDS = 30.0
DEFAULT_BACKOFF_INITIAL_SECONDS = 5.0
DEFAULT_BACKOFF_MULTIPLIER = 2.0
# Brief grace window in case GitHub's artifact metadata index lags a few seconds behind upload.
DEFAULT_LOOKUP_GRACE_SECONDS = 30.0
DEFAULT_LOOKUP_POLL_INTERVAL_SECONDS = 3.0

CHUNK_BYTES = 1024 * 1024
MAX_REDIRECTIONS = 5
MAX_REDIRECT_REPEATS = 2
GITHUB_API_VERSION = "2022-11-28"
DEFAULT_USER_AGENT = "Steve-CI-artifact/1"
_HEX_DIGITS = frozenset("0123456789abcdef")


class DownloadFailureKind(str, Enum):
    ARTIFACT_NOT_FOUND = "artifact_not_found"
    HTTP_RETRYABLE = "http_retryable"
    HTTP_TERMINAL = "http_terminal"
    NETWORK_ERROR = "network_error"
    ATTEMPT_TIMEOUT = "attempt_timeout"
    LOW_SPEED_ABORT = "low_speed_abort"
    INTEGRITY_ERROR = "integrity_error"
    SECURITY_ERROR = "security_error"


RETRYABLE_FAILURES: frozenset[DownloadFailureKind] = frozenset({
    DownloadFailureKind.HTTP_RETRYABLE,
    DownloadFailureKind.NETWORK_ERROR,
    DownloadFailureKind.ATTEMPT_TIMEOUT,
    DownloadFailureKind.LOW_SPEED_ABORT,
    DownloadFailureKind.INTEGRITY_ERROR,
})


class ArtifactDownloadError(RuntimeError):
    def __init__(self, kind: DownloadFailureKind, message: str) -> None:
        super().__init__(message)
        self.kind = kind


@dataclass(frozen=True)
class ArtifactMeta:
    artifact_id: int
    name: str
    size_in_bytes: int | None
    sha256_digest: str | None


@dataclass(frozen=True)
class AttemptMetric:
    attempt: int
    succeeded: bool
    bytes_downloaded: int
    elapsed_seconds: float
    failure_kind: DownloadFailureKind | None = None
    detail: str = ""


@dataclass(frozen=True)
class DownloadResult:
    artifact: ArtifactMeta
    extracted_files: tuple[str, ...]
    attempts: tuple[AttemptMetric, ...]
    total_elapsed_seconds: float


def validate_artifact_url(url: str, *, api_host: str) -> str:
    """Validate that `url` uses HTTPS on a permitted GitHub API or artifact storage host."""
    parts = urllib.parse.urlsplit(url)
    try:
        valid_port = parts.port in (None, 443)
    except ValueError:
        valid_port = False
    host = (parts.hostname or "").lower()
    permitted = (
        host == api_host.lower()
        or host == "api.github.com"
        or (host.endswith(".githubusercontent.com") and len(host) > len(".githubusercontent.com"))
        or (host.endswith(".blob.core.windows.net") and len(host) > len(".blob.core.windows.net"))
        or (host.endswith(".blob.storage.azure.net") and len(host) > len(".blob.storage.azure.net"))
    )
    if (
        parts.scheme != "https"
        or parts.username
        or parts.password
        or parts.fragment
        or not valid_port
        or any(c.isspace() or ord(c) < 32 for c in url)
        or not permitted
    ):
        raise ArtifactDownloadError(
            DownloadFailureKind.SECURITY_ERROR,
            f"refused redirect/URL outside permitted artifact HTTPS hosts (host={host or '<empty>'})",
        )
    return host


class ArtifactRedirectHandler(urllib.request.HTTPRedirectHandler):
    max_redirections = MAX_REDIRECTIONS
    max_repeats = MAX_REDIRECT_REPEATS

    def __init__(self, *, api_host: str) -> None:
        super().__init__()
        self._api_host = api_host.lower()

    def redirect_request(self, req, fp, code, msg, headers, newurl):
        host = validate_artifact_url(newurl, api_host=self._api_host)
        result = super().redirect_request(req, fp, code, msg, headers, newurl)
        if result is not None and host != self._api_host:
            for group in (result.headers, result.unredirected_hdrs):
                for name in list(group):
                    if name.lower() in ("authorization", "x-github-api-version", "accept"):
                        del group[name]
        return result


def build_opener(*, api_host: str):
    return urllib.request.build_opener(
        ArtifactRedirectHandler(api_host=api_host),
        urllib.request.HTTPSHandler(context=ssl.create_default_context()),
    )


def _api_headers(token: str | None) -> dict[str, str]:
    headers = {
        "Accept": "application/vnd.github+json",
        "X-GitHub-Api-Version": GITHUB_API_VERSION,
        "User-Agent": DEFAULT_USER_AGENT,
    }
    if token:
        headers["Authorization"] = f"Bearer {token}"
    return headers


def _parse_sha256_digest(raw: object) -> str | None:
    if not isinstance(raw, str) or not raw:
        return None
    if not raw.startswith("sha256:"):
        return None
    hex_part = raw[len("sha256:"):].lower()
    if len(hex_part) != 64 or any(c not in _HEX_DIGITS for c in hex_part):
        return None
    return hex_part


def resolve_artifact(
    opener,
    *,
    api_base: str,
    repository: str,
    run_id: int,
    artifact_name: str,
    token: str | None,
    socket_timeout: float,
    lookup_grace_seconds: float,
    poll_interval_seconds: float,
    monotonic: Callable[[], float],
    sleep: Callable[[float], None],
) -> ArtifactMeta:
    """Look up the newest non-expired artifact matching `artifact_name` on `run_id`."""
    api_host = (urllib.parse.urlsplit(api_base).hostname or "api.github.com").lower()
    encoded_name = urllib.parse.quote(artifact_name, safe="")
    url = f"{api_base.rstrip('/')}/repos/{repository}/actions/runs/{run_id}/artifacts?name={encoded_name}&per_page=100"
    validate_artifact_url(url, api_host=api_host)

    deadline = monotonic() + lookup_grace_seconds
    while True:
        req = urllib.request.Request(url, headers=_api_headers(token))
        try:
            with opener.open(req, timeout=socket_timeout) as resp:
                payload = json.loads(resp.read().decode("utf-8"))
        except urllib.error.HTTPError as err:
            code = err.code
            err.close()
            if code in (429,) or code >= 500:
                if monotonic() < deadline:
                    sleep(poll_interval_seconds)
                    continue
                raise ArtifactDownloadError(
                    DownloadFailureKind.HTTP_RETRYABLE,
                    f"artifact lookup HTTP {code}",
                ) from None
            raise ArtifactDownloadError(
                DownloadFailureKind.HTTP_TERMINAL,
                f"artifact lookup failed with HTTP {code}",
            ) from None
        except (OSError, http.client.HTTPException, ValueError) as err:
            if monotonic() < deadline:
                sleep(poll_interval_seconds)
                continue
            raise ArtifactDownloadError(
                DownloadFailureKind.NETWORK_ERROR,
                f"artifact lookup network error ({type(err).__name__})",
            ) from None

        artifacts = payload.get("artifacts") if isinstance(payload, dict) else None
        matches = [
            item
            for item in (artifacts if isinstance(artifacts, list) else [])
            if isinstance(item, dict)
            and item.get("name") == artifact_name
            and not item.get("expired", False)
            and isinstance(item.get("id"), int)
        ]
        if matches:
            matches.sort(key=lambda item: int(item["id"]), reverse=True)
            chosen = matches[0]
            raw_size = chosen.get("size_in_bytes")
            size = raw_size if isinstance(raw_size, int) and raw_size >= 0 else None
            return ArtifactMeta(
                artifact_id=int(chosen["id"]),
                name=artifact_name,
                size_in_bytes=size,
                sha256_digest=_parse_sha256_digest(chosen.get("digest")),
            )

        if monotonic() < deadline:
            sleep(poll_interval_seconds)
            continue
        raise ArtifactDownloadError(
            DownloadFailureKind.ARTIFACT_NOT_FOUND,
            f"artifact {artifact_name!r} not found on run {run_id}",
        )


def _stream_zip_once(
    opener,
    *,
    zip_url: str,
    api_host: str,
    token: str | None,
    dest_zip: Path,
    expected_sha256: str | None,
    attempt_timeout_seconds: float,
    socket_timeout_seconds: float,
    low_speed_bytes_per_sec: int,
    low_speed_window_seconds: float,
    monotonic: Callable[[], float],
) -> int:
    """Download one attempt of an artifact ZIP with hard timeout and rolling low-speed abort."""
    validate_artifact_url(zip_url, api_host=api_host)
    started = monotonic()
    deadline = started + attempt_timeout_seconds
    req = urllib.request.Request(zip_url, headers=_api_headers(token))

    try:
        remaining = max(1.0, deadline - monotonic())
        response = opener.open(req, timeout=min(socket_timeout_seconds, remaining))
    except ArtifactDownloadError:
        raise
    except urllib.error.HTTPError as err:
        code = err.code
        err.close()
        kind = DownloadFailureKind.HTTP_RETRYABLE if (code == 429 or code >= 500) else DownloadFailureKind.HTTP_TERMINAL
        raise ArtifactDownloadError(kind, f"artifact download HTTP {code}") from None
    except (TimeoutError, OSError, http.client.HTTPException) as err:
        raise ArtifactDownloadError(
            DownloadFailureKind.NETWORK_ERROR,
            f"artifact download open error ({type(err).__name__})",
        ) from None

    with response:
        final_url = response.geturl()
        if final_url:
            validate_artifact_url(final_url, api_host=api_host)
        status = getattr(response, "status", 200)
        if status != 200:
            kind = (
                DownloadFailureKind.HTTP_RETRYABLE
                if (status == 429 or status >= 500)
                else DownloadFailureKind.HTTP_TERMINAL
            )
            raise ArtifactDownloadError(kind, f"unexpected HTTP status {status}")

        declared_len: int | None = None
        raw_len = response.headers.get("Content-Length") if response.headers else None
        if raw_len is not None:
            if not (isinstance(raw_len, str) and raw_len.isascii() and raw_len.isdigit()):
                raise ArtifactDownloadError(DownloadFailureKind.INTEGRITY_ERROR, "invalid Content-Length header")
            declared_len = int(raw_len)

        read_chunk = getattr(response, "read1", response.read)
        sha = hashlib.sha256() if expected_sha256 else None
        total = 0
        samples: deque[tuple[float, int]] = deque([(started, 0)])

        with dest_zip.open("wb") as out_file:
            while True:
                now = monotonic()
                if now > deadline:
                    raise ArtifactDownloadError(
                        DownloadFailureKind.ATTEMPT_TIMEOUT,
                        f"download exceeded {attempt_timeout_seconds:.0f}s attempt timeout at {total / (1024 * 1024):.1f} MiB",
                    )
                try:
                    block = read_chunk(CHUNK_BYTES)
                except (TimeoutError, OSError, http.client.HTTPException) as err:
                    raise ArtifactDownloadError(
                        DownloadFailureKind.NETWORK_ERROR,
                        f"stream read failed ({type(err).__name__}) at {total / (1024 * 1024):.1f} MiB",
                    ) from None
                if not block:
                    break
                out_file.write(block)
                if sha is not None:
                    sha.update(block)
                total += len(block)

                now = monotonic()
                if now > deadline:
                    raise ArtifactDownloadError(
                        DownloadFailureKind.ATTEMPT_TIMEOUT,
                        f"download exceeded {attempt_timeout_seconds:.0f}s attempt timeout at {total / (1024 * 1024):.1f} MiB",
                    )
                if not samples or now - samples[-1][0] >= 1.0:
                    samples.append((now, total))
                if low_speed_bytes_per_sec > 0 and now - started >= low_speed_window_seconds:
                    cutoff = now - low_speed_window_seconds
                    while len(samples) >= 2 and samples[1][0] <= cutoff:
                        samples.popleft()
                    ref_t, ref_b = samples[0]
                    window_dt = now - ref_t
                    if window_dt >= low_speed_window_seconds:
                        rate = (total - ref_b) / window_dt
                        if rate < low_speed_bytes_per_sec:
                            raise ArtifactDownloadError(
                                DownloadFailureKind.LOW_SPEED_ABORT,
                                (
                                    f"sustained speed {rate / (1024 * 1024):.2f} MiB/s over {window_dt:.0f}s "
                                    f"below {low_speed_bytes_per_sec / (1024 * 1024):.1f} MiB/s floor "
                                    f"at {total / (1024 * 1024):.1f} MiB"
                                ),
                            )

        if total == 0:
            raise ArtifactDownloadError(DownloadFailureKind.INTEGRITY_ERROR, "downloaded artifact ZIP is empty")
        if declared_len is not None and total != declared_len:
            raise ArtifactDownloadError(
                DownloadFailureKind.INTEGRITY_ERROR,
                f"truncated artifact ZIP: got {total} bytes, expected Content-Length {declared_len}",
            )
        if sha is not None and sha.hexdigest() != expected_sha256:
            raise ArtifactDownloadError(
                DownloadFailureKind.INTEGRITY_ERROR,
                "downloaded artifact ZIP SHA-256 digest mismatch",
            )
        return total


def _safe_extract_zip(zip_path: Path, dest_dir: Path, *, expect_file: str | None) -> tuple[str, ...]:
    """Validate and safely extract a downloaded artifact ZIP into `dest_dir`."""
    dest = dest_dir.resolve()
    dest.mkdir(parents=True, exist_ok=True)
    extracted: list[str] = []
    stage_dir = Path(tempfile.mkdtemp(prefix=".artifact-extract-", dir=str(dest)))
    try:
        try:
            zf = zipfile.ZipFile(zip_path, "r")
        except (zipfile.BadZipFile, OSError) as err:
            raise ArtifactDownloadError(
                DownloadFailureKind.INTEGRITY_ERROR,
                f"corrupt artifact ZIP ({type(err).__name__})",
            ) from None

        with zf:
            for info in zf.infolist():
                if info.is_dir():
                    continue
                if info.filename.startswith("/") or "\\" in info.filename:
                    raise ArtifactDownloadError(
                        DownloadFailureKind.SECURITY_ERROR,
                        f"unsafe ZIP entry path: {info.filename!r}",
                    )
                rel = PurePosixPath(info.filename)
                if not rel.parts or any(part in ("..", "") for part in rel.parts):
                    raise ArtifactDownloadError(
                        DownloadFailureKind.SECURITY_ERROR,
                        f"path traversal in ZIP entry: {info.filename!r}",
                    )
                mode = (info.external_attr >> 16) & 0o170000
                if mode == stat.S_IFLNK:
                    raise ArtifactDownloadError(
                        DownloadFailureKind.SECURITY_ERROR,
                        f"symlink refused in artifact ZIP: {info.filename!r}",
                    )
                staged_target = stage_dir.joinpath(*rel.parts)
                staged_target.parent.mkdir(parents=True, exist_ok=True)
                try:
                    with zf.open(info, "r") as src_f, staged_target.open("wb") as dst_f:
                        shutil.copyfileobj(src_f, dst_f, length=CHUNK_BYTES)
                except (zipfile.BadZipFile, zlib_error(), OSError) as err:
                    raise ArtifactDownloadError(
                        DownloadFailureKind.INTEGRITY_ERROR,
                        f"corrupt ZIP member {info.filename!r} ({type(err).__name__})",
                    ) from None
                extracted.append(str(rel))

        if not extracted:
            raise ArtifactDownloadError(DownloadFailureKind.INTEGRITY_ERROR, "artifact ZIP contained no files")
        if expect_file is not None:
            expected_rel = str(PurePosixPath(expect_file))
            if expected_rel not in extracted:
                raise ArtifactDownloadError(
                    DownloadFailureKind.INTEGRITY_ERROR,
                    f"expected file {expect_file!r} missing from artifact ZIP (got {extracted!r})",
                )
            if (stage_dir / expected_rel).stat().st_size == 0:
                raise ArtifactDownloadError(
                    DownloadFailureKind.INTEGRITY_ERROR,
                    f"expected file {expect_file!r} is empty",
                )

        for rel_str in extracted:
            src_item = stage_dir / rel_str
            final_item = dest / rel_str
            final_item.parent.mkdir(parents=True, exist_ok=True)
            os.replace(src_item, final_item)
        return tuple(extracted)
    finally:
        shutil.rmtree(stage_dir, ignore_errors=True)


def zlib_error():
    import zlib

    return zlib.error


def _append_step_summary(line: str) -> None:
    summary_path = os.environ.get("GITHUB_STEP_SUMMARY")
    if not summary_path:
        return
    try:
        with open(summary_path, "a", encoding="utf-8") as f:
            f.write(line + "\n")
    except OSError:
        pass


def download_artifact(
    *,
    api_base: str,
    repository: str,
    run_id: int,
    artifact_name: str,
    dest_dir: Path,
    token: str | None,
    expect_file: str | None = None,
    max_attempts: int = DEFAULT_MAX_ATTEMPTS,
    attempt_timeout_seconds: float = DEFAULT_ATTEMPT_TIMEOUT_SECONDS,
    socket_timeout_seconds: float = DEFAULT_SOCKET_TIMEOUT_SECONDS,
    low_speed_bytes_per_sec: int = DEFAULT_LOW_SPEED_BYTES_PER_SEC,
    low_speed_window_seconds: float = DEFAULT_LOW_SPEED_WINDOW_SECONDS,
    backoff_initial_seconds: float = DEFAULT_BACKOFF_INITIAL_SECONDS,
    backoff_multiplier: float = DEFAULT_BACKOFF_MULTIPLIER,
    lookup_grace_seconds: float = DEFAULT_LOOKUP_GRACE_SECONDS,
    poll_interval_seconds: float = DEFAULT_LOOKUP_POLL_INTERVAL_SECONDS,
    opener=None,
    monotonic: Callable[[], float] = time.monotonic,
    sleep: Callable[[float], None] = time.sleep,
    out: TextIO = sys.stdout,
) -> DownloadResult:
    """Resolve, download (with retry + low-speed abort), verify, and extract a run artifact."""
    if max_attempts < 1:
        raise ValueError("max_attempts must be >= 1")
    api_host = (urllib.parse.urlsplit(api_base).hostname or "api.github.com").lower()
    client = opener if opener is not None else build_opener(api_host=api_host)
    overall_start = monotonic()

    meta = resolve_artifact(
        client,
        api_base=api_base,
        repository=repository,
        run_id=run_id,
        artifact_name=artifact_name,
        token=token,
        socket_timeout=socket_timeout_seconds,
        lookup_grace_seconds=lookup_grace_seconds,
        poll_interval_seconds=poll_interval_seconds,
        monotonic=monotonic,
        sleep=sleep,
    )
    zip_url = f"{api_base.rstrip('/')}/repos/{repository}/actions/artifacts/{meta.artifact_id}/zip"
    attempts: list[AttemptMetric] = []
    dest = dest_dir.resolve()
    dest.mkdir(parents=True, exist_ok=True)
    last_error: ArtifactDownloadError | None = None

    for attempt in range(1, max_attempts + 1):
        att_start = monotonic()
        tmp_zip = dest / f".artifact-{meta.artifact_id}-attempt-{attempt}-{os.getpid()}.zip.part"
        try:
            nbytes = _stream_zip_once(
                client,
                zip_url=zip_url,
                api_host=api_host,
                token=token,
                dest_zip=tmp_zip,
                expected_sha256=meta.sha256_digest,
                attempt_timeout_seconds=attempt_timeout_seconds,
                socket_timeout_seconds=socket_timeout_seconds,
                low_speed_bytes_per_sec=low_speed_bytes_per_sec,
                low_speed_window_seconds=low_speed_window_seconds,
                monotonic=monotonic,
            )
            extracted = _safe_extract_zip(tmp_zip, dest, expect_file=expect_file)
            elapsed = max(0.001, monotonic() - att_start)
            metric = AttemptMetric(
                attempt=attempt,
                succeeded=True,
                bytes_downloaded=nbytes,
                elapsed_seconds=elapsed,
            )
            attempts.append(metric)
            mib = nbytes / (1024 * 1024)
            summary = (
                f"artifact download {artifact_name!r}: ok on attempt {attempt}/{max_attempts} "
                f"({mib:.1f} MiB in {elapsed:.1f}s, {mib / elapsed:.1f} MiB/s)"
            )
            print(summary, file=out, flush=True)
            _append_step_summary(f"- {summary}")
            return DownloadResult(
                artifact=meta,
                extracted_files=extracted,
                attempts=tuple(attempts),
                total_elapsed_seconds=max(0.001, monotonic() - overall_start),
            )
        except ArtifactDownloadError as err:
            elapsed = max(0.001, monotonic() - att_start)
            partial_bytes = tmp_zip.stat().st_size if tmp_zip.exists() else 0
            metric = AttemptMetric(
                attempt=attempt,
                succeeded=False,
                bytes_downloaded=partial_bytes,
                elapsed_seconds=elapsed,
                failure_kind=err.kind,
                detail=str(err),
            )
            attempts.append(metric)
            last_error = err
            print(
                f"artifact download {artifact_name!r}: attempt {attempt}/{max_attempts} failed "
                f"[{err.kind.value}] after {elapsed:.1f}s: {err}",
                file=out,
                flush=True,
            )
            if err.kind not in RETRYABLE_FAILURES or attempt >= max_attempts:
                break
            delay = backoff_initial_seconds * (backoff_multiplier ** (attempt - 1))
            print(f"artifact download {artifact_name!r}: retrying in {delay:.0f}s with a fresh SAS URL", file=out, flush=True)
            sleep(delay)
        finally:
            tmp_zip.unlink(missing_ok=True)

    assert last_error is not None
    raise last_error


def build_parser() -> argparse.ArgumentParser:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--name", required=True, help="GitHub Actions artifact name")
    parser.add_argument("--run-id", type=int, help="workflow run ID (default: GITHUB_RUN_ID)")
    parser.add_argument("--repository", help="owner/repo (default: GITHUB_REPOSITORY)")
    parser.add_argument("--api-url", help="GitHub API base URL (default: GITHUB_API_URL or https://api.github.com)")
    parser.add_argument("--dest", type=Path, default=Path("."), help="destination directory")
    parser.add_argument("--expect-file", help="relative file path required inside the downloaded ZIP")
    parser.add_argument("--max-attempts", type=int, default=DEFAULT_MAX_ATTEMPTS)
    parser.add_argument("--attempt-timeout", type=float, default=DEFAULT_ATTEMPT_TIMEOUT_SECONDS)
    parser.add_argument("--socket-timeout", type=float, default=DEFAULT_SOCKET_TIMEOUT_SECONDS)
    parser.add_argument("--low-speed-bytes", type=int, default=DEFAULT_LOW_SPEED_BYTES_PER_SEC)
    parser.add_argument("--low-speed-window", type=float, default=DEFAULT_LOW_SPEED_WINDOW_SECONDS)
    return parser


def main(argv: Sequence[str] | None = None, env: Mapping[str, str] = os.environ) -> int:
    args = build_parser().parse_args(argv)
    repository = args.repository or env.get("GITHUB_REPOSITORY", "")
    run_id = args.run_id if args.run_id is not None else int(env.get("GITHUB_RUN_ID", "0"))
    api_base = args.api_url or env.get("GITHUB_API_URL", "https://api.github.com")
    token = env.get("GITHUB_TOKEN") or env.get("GH_TOKEN")
    if not repository or run_id <= 0:
        print("✗ --repository/GITHUB_REPOSITORY and --run-id/GITHUB_RUN_ID are required", file=sys.stderr, flush=True)
        return 2
    try:
        download_artifact(
            api_base=api_base,
            repository=repository,
            run_id=run_id,
            artifact_name=args.name,
            dest_dir=args.dest,
            token=token,
            expect_file=args.expect_file,
            max_attempts=args.max_attempts,
            attempt_timeout_seconds=args.attempt_timeout,
            socket_timeout_seconds=args.socket_timeout,
            low_speed_bytes_per_sec=args.low_speed_bytes,
            low_speed_window_seconds=args.low_speed_window,
        )
    except ArtifactDownloadError as err:
        print(f"✗ [{err.kind.value}] {err}", file=sys.stderr, flush=True)
        return 1
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
