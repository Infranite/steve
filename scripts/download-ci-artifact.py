#!/usr/bin/env python3
"""Resilient GitHub Actions artifact downloader with total time budget, budget-aware abort, and HTTP Range resume.

Replaces unguarded `actions/download-artifact` calls for multi-GB test archives so a stalled
or severely throttled Azure Blob Storage edge fails fast and switches to a fresh SAS URL while
preserving already-downloaded bytes via HTTP `Range` resume instead of discarding progress or
aborting viable transfers.

Security and integrity invariants:
- Only HTTPS URLs on the GitHub API host (`api.github.com` or `GITHUB_API_URL`),
  `*.githubusercontent.com`, `*.blob.core.windows.net`, and `*.blob.storage.azure.net` are permitted.
- `Authorization`, `X-GitHub-Api-Version`, and `Accept` are stripped on every redirect away from
  the GitHub API host (while `Range` is forwarded to the storage URL for resume).
- Redirect URLs and SAS query parameters are never printed in logs or errors.
- Downloaded ZIPs verify `Content-Length` / `Content-Range`, full-file SHA-256 `digest` (when
  reported by GitHub), safe relative member paths (no `..`, no absolute paths, no symlinks),
  and expected file presence.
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
import re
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

# Five attempts tolerate transient Azure Blob edge stalls or resets while HTTP Range resume keeps
# progress across attempts; overall wall-clock is hard-capped by `DEFAULT_TOTAL_TIMEOUT_SECONDS`.
DEFAULT_MAX_ATTEMPTS = 5
# 13-minute total download budget stays safely inside the 15-minute CI step timeout while giving
# a ~2.7 GiB archive ample headroom even on a slower ~4-5 MiB/s edge (~9.2 min at 5 MiB/s).
DEFAULT_TOTAL_TIMEOUT_SECONDS = 780.0
# Individual socket read timeout to catch silent TCP hangs promptly.
DEFAULT_SOCKET_TIMEOUT_SECONDS = 30.0
# Hard abnormal-stall floor: sustained throughput below 1 MiB/s over 45s indicates a wedged flow
# (>45 min for 2.7 GiB) and always aborts to avoid burning the remaining budget.
DEFAULT_MIN_SPEED_BYTES_PER_SEC = 1 * 1024 * 1024
# 45-second rolling window smooths short TCP congestion dips without waiting minutes on a bad edge.
DEFAULT_LOW_SPEED_WINDOW_SECONDS = 45.0
DEFAULT_BACKOFF_INITIAL_SECONDS = 3.0
DEFAULT_BACKOFF_MULTIPLIER = 2.0
DEFAULT_BACKOFF_MAX_SECONDS = 15.0
# Brief grace window in case GitHub's artifact metadata index lags a few seconds behind upload.
DEFAULT_LOOKUP_GRACE_SECONDS = 30.0
DEFAULT_LOOKUP_POLL_INTERVAL_SECONDS = 3.0

CHUNK_BYTES = 1024 * 1024
MAX_REDIRECTIONS = 5
MAX_REDIRECT_REPEATS = 2
GITHUB_API_VERSION = "2022-11-28"
DEFAULT_USER_AGENT = "Steve-CI-artifact/2"
_HEX_DIGITS = frozenset("0123456789abcdef")
_CONTENT_RANGE_RE = re.compile(r"^bytes (\d+)-(\d+)/(\d+)$")


class DownloadFailureKind(str, Enum):
    ARTIFACT_NOT_FOUND = "artifact_not_found"
    HTTP_RETRYABLE = "http_retryable"
    HTTP_TERMINAL = "http_terminal"
    NETWORK_ERROR = "network_error"
    TOTAL_TIMEOUT = "total_timeout"
    LOW_SPEED_ABORT = "low_speed_abort"
    TRUNCATED_STREAM = "truncated_stream"
    RANGE_MISMATCH = "range_mismatch"
    INTEGRITY_ERROR = "integrity_error"
    SECURITY_ERROR = "security_error"


RETRYABLE_FAILURES: frozenset[DownloadFailureKind] = frozenset({
    DownloadFailureKind.HTTP_RETRYABLE,
    DownloadFailureKind.NETWORK_ERROR,
    DownloadFailureKind.LOW_SPEED_ABORT,
    DownloadFailureKind.TRUNCATED_STREAM,
    DownloadFailureKind.RANGE_MISMATCH,
    DownloadFailureKind.INTEGRITY_ERROR,
})

# Failures where bytes already written to `.part` remain valid and can be resumed via HTTP Range.
RESUMABLE_FAILURES: frozenset[DownloadFailureKind] = frozenset({
    DownloadFailureKind.HTTP_RETRYABLE,
    DownloadFailureKind.NETWORK_ERROR,
    DownloadFailureKind.LOW_SPEED_ABORT,
    DownloadFailureKind.TRUNCATED_STREAM,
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
class SpeedDecision:
    abort: bool
    rate_bytes_per_sec: float
    required_bytes_per_sec: float | None
    effective_floor_bytes_per_sec: float
    reason: str


@dataclass(frozen=True)
class StreamOutcome:
    bytes_written_this_attempt: int
    final_size: int
    total_size: int | None
    resumed_from: int


@dataclass(frozen=True)
class AttemptMetric:
    attempt: int
    succeeded: bool
    bytes_downloaded: int
    resumed_from: int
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


def _api_headers(token: str | None, *, resume_offset: int = 0) -> dict[str, str]:
    headers = {
        "Accept": "application/vnd.github+json",
        "X-GitHub-Api-Version": GITHUB_API_VERSION,
        "User-Agent": DEFAULT_USER_AGENT,
    }
    if token:
        headers["Authorization"] = f"Bearer {token}"
    if resume_offset > 0:
        headers["Range"] = f"bytes={resume_offset}-"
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


def _parse_content_range(raw: str | None) -> tuple[int, int, int]:
    """Parse an RFC 9110 `Content-Range: bytes start-end/total` header."""
    if not isinstance(raw, str):
        raise ArtifactDownloadError(DownloadFailureKind.RANGE_MISMATCH, "missing Content-Range header on HTTP 206")
    match = _CONTENT_RANGE_RE.match(raw.strip())
    if not match:
        raise ArtifactDownloadError(DownloadFailureKind.RANGE_MISMATCH, f"invalid Content-Range header: {raw!r}")
    start, end, total = (int(match.group(1)), int(match.group(2)), int(match.group(3)))
    if start < 0 or end < start or total <= end:
        raise ArtifactDownloadError(DownloadFailureKind.RANGE_MISMATCH, f"inconsistent Content-Range header: {raw!r}")
    return start, end, total


def _sha256_file(path: Path) -> str:
    with path.open("rb") as f:
        return hashlib.file_digest(f, "sha256").hexdigest()


def evaluate_transfer_speed(
    *,
    rate_bytes_per_sec: float,
    window_seconds: float,
    bytes_downloaded_total: int,
    expected_total_bytes: int | None,
    remaining_budget_seconds: float,
    min_speed_bytes_per_sec: int,
    can_retry: bool,
) -> SpeedDecision:
    """Decide whether sustained throughput should abort this connection and switch edges.

    Rules:
    1. Below `min_speed_bytes_per_sec` (hard abnormal stall floor, default 1 MiB/s) always aborts
       so a wedged connection fails fast rather than consuming the remaining step budget.
    2. When a retry remains (`can_retry=True`) and `expected_total_bytes` is known, compute the
       minimum sustained rate needed to finish the remaining bytes within `remaining_budget_seconds`:
           required_rate = remaining_bytes / max(1.0, remaining_budget_seconds)
       If `rate_bytes_per_sec < required_rate`, abort early to switch to a fresh SAS URL / storage
       edge while keeping the downloaded bytes on disk for HTTP `Range` resume.
    3. On the final attempt (`can_retry=False`), never abort above `min_speed_bytes_per_sec`:
       with no edge switch left, letting a >1 MiB/s transfer run up to `total_timeout_seconds`
       guarantees retrying never fails a download that would have finished without retries.
    """
    required_rate: float | None = None
    remaining_bytes: int | None = None
    if expected_total_bytes is not None:
        remaining_bytes = max(0, expected_total_bytes - bytes_downloaded_total)
        if remaining_bytes == 0:
            return SpeedDecision(
                abort=False,
                rate_bytes_per_sec=rate_bytes_per_sec,
                required_bytes_per_sec=0.0,
                effective_floor_bytes_per_sec=float(min_speed_bytes_per_sec),
                reason="",
            )
        required_rate = remaining_bytes / max(1.0, remaining_budget_seconds)

    if min_speed_bytes_per_sec > 0 and rate_bytes_per_sec < min_speed_bytes_per_sec:
        mib_s = rate_bytes_per_sec / (1024 * 1024)
        floor_mib_s = min_speed_bytes_per_sec / (1024 * 1024)
        pos_mib = bytes_downloaded_total / (1024 * 1024)
        return SpeedDecision(
            abort=True,
            rate_bytes_per_sec=rate_bytes_per_sec,
            required_bytes_per_sec=required_rate,
            effective_floor_bytes_per_sec=float(min_speed_bytes_per_sec),
            reason=(
                f"sustained speed {mib_s:.2f} MiB/s over {window_seconds:.0f}s "
                f"below {floor_mib_s:.1f} MiB/s abnormal stall floor at {pos_mib:.1f} MiB"
            ),
        )

    if can_retry and required_rate is not None and rate_bytes_per_sec < required_rate:
        assert remaining_bytes is not None
        mib_s = rate_bytes_per_sec / (1024 * 1024)
        req_mib_s = required_rate / (1024 * 1024)
        rem_mib = remaining_bytes / (1024 * 1024)
        pos_mib = bytes_downloaded_total / (1024 * 1024)
        return SpeedDecision(
            abort=True,
            rate_bytes_per_sec=rate_bytes_per_sec,
            required_bytes_per_sec=required_rate,
            effective_floor_bytes_per_sec=max(float(min_speed_bytes_per_sec), required_rate),
            reason=(
                f"sustained speed {mib_s:.2f} MiB/s over {window_seconds:.0f}s cannot finish "
                f"remaining {rem_mib:.1f} MiB within {max(0.0, remaining_budget_seconds):.0f}s budget "
                f"(need >= {req_mib_s:.2f} MiB/s) at {pos_mib:.1f} MiB"
            ),
        )

    eff_floor = float(min_speed_bytes_per_sec)
    if can_retry and required_rate is not None:
        eff_floor = max(eff_floor, required_rate)
    return SpeedDecision(
        abort=False,
        rate_bytes_per_sec=rate_bytes_per_sec,
        required_bytes_per_sec=required_rate,
        effective_floor_bytes_per_sec=eff_floor,
        reason="",
    )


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
    resume_offset: int,
    known_total_bytes: int | None,
    fallback_total_bytes: int | None,
    expected_sha256: str | None,
    overall_deadline: float,
    total_timeout_seconds: float,
    socket_timeout_seconds: float,
    min_speed_bytes_per_sec: int,
    low_speed_window_seconds: float,
    can_retry: bool,
    monotonic: Callable[[], float],
) -> StreamOutcome:
    """Download or resume an artifact ZIP within `overall_deadline` using budget-aware speed checks."""
    validate_artifact_url(zip_url, api_host=api_host)
    started = monotonic()
    remaining_before_open = overall_deadline - started
    if remaining_before_open <= 0:
        raise ArtifactDownloadError(
            DownloadFailureKind.TOTAL_TIMEOUT,
            f"download exceeded {total_timeout_seconds:.0f}s total budget at {resume_offset / (1024 * 1024):.1f} MiB",
        )

    req = urllib.request.Request(zip_url, headers=_api_headers(token, resume_offset=resume_offset))
    try:
        response = opener.open(req, timeout=min(socket_timeout_seconds, max(1.0, remaining_before_open)))
    except ArtifactDownloadError:
        raise
    except urllib.error.HTTPError as err:
        code = err.code
        err.close()
        if code == 416 and resume_offset > 0:
            raise ArtifactDownloadError(
                DownloadFailureKind.RANGE_MISMATCH,
                f"artifact download HTTP 416 for resume offset {resume_offset}",
            ) from None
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

        declared_len: int | None = None
        raw_len = response.headers.get("Content-Length") if response.headers else None
        if raw_len is not None:
            if not (isinstance(raw_len, str) and raw_len.isascii() and raw_len.isdigit()):
                raise ArtifactDownloadError(DownloadFailureKind.INTEGRITY_ERROR, "invalid Content-Length header")
            declared_len = int(raw_len)

        effective_resume = 0
        response_total_bytes: int | None = known_total_bytes if known_total_bytes is not None else fallback_total_bytes
        if status == 206:
            if resume_offset <= 0:
                raise ArtifactDownloadError(
                    DownloadFailureKind.INTEGRITY_ERROR,
                    "unexpected HTTP 206 without Range request",
                )
            start, end, range_total = _parse_content_range(
                response.headers.get("Content-Range") if response.headers else None
            )
            if start != resume_offset or end != range_total - 1:
                raise ArtifactDownloadError(
                    DownloadFailureKind.RANGE_MISMATCH,
                    f"unexpected Content-Range {start}-{end}/{range_total} for resume offset {resume_offset}",
                )
            expected_part_len = end - start + 1
            if declared_len is not None and declared_len != expected_part_len:
                raise ArtifactDownloadError(
                    DownloadFailureKind.INTEGRITY_ERROR,
                    f"Content-Length {declared_len} disagrees with Content-Range length {expected_part_len}",
                )
            if known_total_bytes is not None and range_total != known_total_bytes:
                raise ArtifactDownloadError(
                    DownloadFailureKind.INTEGRITY_ERROR,
                    f"artifact total size changed across attempts ({known_total_bytes} -> {range_total})",
                )
            effective_resume = resume_offset
            response_total_bytes = range_total
            declared_len = expected_part_len
        elif status == 200:
            # Either fresh download or server ignored Range and returned the full representation.
            effective_resume = 0
            if declared_len is not None:
                if known_total_bytes is not None and declared_len != known_total_bytes:
                    raise ArtifactDownloadError(
                        DownloadFailureKind.INTEGRITY_ERROR,
                        f"artifact total size changed across attempts ({known_total_bytes} -> {declared_len})",
                    )
                response_total_bytes = declared_len
        elif status == 416 and resume_offset > 0:
            raise ArtifactDownloadError(
                DownloadFailureKind.RANGE_MISMATCH,
                f"artifact download HTTP 416 for resume offset {resume_offset}",
            )
        else:
            kind = (
                DownloadFailureKind.HTTP_RETRYABLE
                if (status == 429 or status >= 500)
                else DownloadFailureKind.HTTP_TERMINAL
            )
            raise ArtifactDownloadError(kind, f"unexpected HTTP status {status}")

        read_chunk = getattr(response, "read1", response.read)
        sha = hashlib.sha256() if (expected_sha256 and effective_resume == 0) else None
        written_this_attempt = 0
        samples: deque[tuple[float, int]] = deque([(started, 0)])

        open_mode = "r+b" if effective_resume > 0 else "wb"
        with dest_zip.open(open_mode) as out_file:
            if effective_resume > 0:
                out_file.seek(effective_resume)
                out_file.truncate(effective_resume)
            while True:
                now = monotonic()
                if now > overall_deadline:
                    pos_mib = (effective_resume + written_this_attempt) / (1024 * 1024)
                    raise ArtifactDownloadError(
                        DownloadFailureKind.TOTAL_TIMEOUT,
                        f"download exceeded {total_timeout_seconds:.0f}s total budget at {pos_mib:.1f} MiB",
                    )
                try:
                    block = read_chunk(CHUNK_BYTES)
                except (TimeoutError, OSError, http.client.HTTPException) as err:
                    pos_mib = (effective_resume + written_this_attempt) / (1024 * 1024)
                    raise ArtifactDownloadError(
                        DownloadFailureKind.NETWORK_ERROR,
                        f"stream read failed ({type(err).__name__}) at {pos_mib:.1f} MiB",
                    ) from None
                if not block:
                    break
                out_file.write(block)
                if sha is not None:
                    sha.update(block)
                written_this_attempt += len(block)
                total_on_disk = effective_resume + written_this_attempt

                now = monotonic()
                if now > overall_deadline:
                    raise ArtifactDownloadError(
                        DownloadFailureKind.TOTAL_TIMEOUT,
                        f"download exceeded {total_timeout_seconds:.0f}s total budget at {total_on_disk / (1024 * 1024):.1f} MiB",
                    )
                if not samples or now - samples[-1][0] >= 1.0:
                    samples.append((now, written_this_attempt))
                if low_speed_window_seconds > 0 and now - started >= low_speed_window_seconds:
                    cutoff = now - low_speed_window_seconds
                    while len(samples) >= 2 and samples[1][0] <= cutoff:
                        samples.popleft()
                    ref_t, ref_b = samples[0]
                    window_dt = now - ref_t
                    if window_dt >= low_speed_window_seconds:
                        rate = (written_this_attempt - ref_b) / window_dt
                        decision = evaluate_transfer_speed(
                            rate_bytes_per_sec=rate,
                            window_seconds=window_dt,
                            bytes_downloaded_total=total_on_disk,
                            expected_total_bytes=response_total_bytes,
                            remaining_budget_seconds=overall_deadline - now,
                            min_speed_bytes_per_sec=min_speed_bytes_per_sec,
                            can_retry=can_retry,
                        )
                        if decision.abort:
                            raise ArtifactDownloadError(DownloadFailureKind.LOW_SPEED_ABORT, decision.reason)

        final_size = effective_resume + written_this_attempt
        if final_size == 0:
            raise ArtifactDownloadError(DownloadFailureKind.INTEGRITY_ERROR, "downloaded artifact ZIP is empty")
        if declared_len is not None:
            if written_this_attempt < declared_len:
                raise ArtifactDownloadError(
                    DownloadFailureKind.TRUNCATED_STREAM,
                    (
                        f"stream ended early at {final_size / (1024 * 1024):.1f} MiB "
                        f"(received {written_this_attempt} of {declared_len} bytes)"
                    ),
                )
            if written_this_attempt > declared_len:
                raise ArtifactDownloadError(
                    DownloadFailureKind.INTEGRITY_ERROR,
                    f"oversized artifact stream: got {written_this_attempt} bytes, expected Content-Length {declared_len}",
                )
        if expected_sha256 is not None:
            digest = sha.hexdigest() if sha is not None else _sha256_file(dest_zip)
            if digest != expected_sha256:
                raise ArtifactDownloadError(
                    DownloadFailureKind.INTEGRITY_ERROR,
                    "downloaded artifact ZIP SHA-256 digest mismatch",
                )
        return StreamOutcome(
            bytes_written_this_attempt=written_this_attempt,
            final_size=final_size,
            total_size=response_total_bytes,
            resumed_from=effective_resume,
        )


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
    total_timeout_seconds: float = DEFAULT_TOTAL_TIMEOUT_SECONDS,
    socket_timeout_seconds: float = DEFAULT_SOCKET_TIMEOUT_SECONDS,
    min_speed_bytes_per_sec: int = DEFAULT_MIN_SPEED_BYTES_PER_SEC,
    low_speed_window_seconds: float = DEFAULT_LOW_SPEED_WINDOW_SECONDS,
    backoff_initial_seconds: float = DEFAULT_BACKOFF_INITIAL_SECONDS,
    backoff_multiplier: float = DEFAULT_BACKOFF_MULTIPLIER,
    backoff_max_seconds: float = DEFAULT_BACKOFF_MAX_SECONDS,
    lookup_grace_seconds: float = DEFAULT_LOOKUP_GRACE_SECONDS,
    poll_interval_seconds: float = DEFAULT_LOOKUP_POLL_INTERVAL_SECONDS,
    opener=None,
    monotonic: Callable[[], float] = time.monotonic,
    sleep: Callable[[float], None] = time.sleep,
    out: TextIO = sys.stdout,
) -> DownloadResult:
    """Resolve, download (with total budget, budget-aware abort, and Range resume), verify, and extract."""
    if max_attempts < 1:
        raise ValueError("max_attempts must be >= 1")
    if total_timeout_seconds <= 0:
        raise ValueError("total_timeout_seconds must be > 0")
    api_host = (urllib.parse.urlsplit(api_base).hostname or "api.github.com").lower()
    client = opener if opener is not None else build_opener(api_host=api_host)
    overall_start = monotonic()
    overall_deadline = overall_start + total_timeout_seconds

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
    part_zip = dest / f".artifact-{meta.artifact_id}-{os.getpid()}.zip.part"
    known_total_bytes: int | None = None
    last_error: ArtifactDownloadError | None = None

    try:
        for attempt in range(1, max_attempts + 1):
            att_start = monotonic()
            resume_offset = part_zip.stat().st_size if part_zip.exists() else 0
            expected_cap = known_total_bytes if known_total_bytes is not None else meta.size_in_bytes
            if resume_offset > 0 and expected_cap is not None and resume_offset >= expected_cap:
                part_zip.unlink(missing_ok=True)
                resume_offset = 0

            can_retry = attempt < max_attempts
            try:
                outcome = _stream_zip_once(
                    client,
                    zip_url=zip_url,
                    api_host=api_host,
                    token=token,
                    dest_zip=part_zip,
                    resume_offset=resume_offset,
                    known_total_bytes=known_total_bytes,
                    fallback_total_bytes=meta.size_in_bytes,
                    expected_sha256=meta.sha256_digest,
                    overall_deadline=overall_deadline,
                    total_timeout_seconds=total_timeout_seconds,
                    socket_timeout_seconds=socket_timeout_seconds,
                    min_speed_bytes_per_sec=min_speed_bytes_per_sec,
                    low_speed_window_seconds=low_speed_window_seconds,
                    can_retry=can_retry,
                    monotonic=monotonic,
                )
                if outcome.total_size is not None:
                    known_total_bytes = outcome.total_size
                extracted = _safe_extract_zip(part_zip, dest, expect_file=expect_file)
                elapsed = max(0.001, monotonic() - att_start)
                total_elapsed = max(0.001, monotonic() - overall_start)
                metric = AttemptMetric(
                    attempt=attempt,
                    succeeded=True,
                    bytes_downloaded=outcome.bytes_written_this_attempt,
                    resumed_from=outcome.resumed_from,
                    elapsed_seconds=elapsed,
                )
                attempts.append(metric)
                mib = outcome.final_size / (1024 * 1024)
                resume_note = (
                    f"; resumed from {outcome.resumed_from / (1024 * 1024):.1f} MiB"
                    if outcome.resumed_from > 0
                    else ""
                )
                summary = (
                    f"artifact download {artifact_name!r}: ok on attempt {attempt}/{max_attempts} "
                    f"({mib:.1f} MiB in {total_elapsed:.1f}s, {mib / total_elapsed:.1f} MiB/s{resume_note})"
                )
                print(summary, file=out, flush=True)
                _append_step_summary(f"- {summary}")
                return DownloadResult(
                    artifact=meta,
                    extracted_files=extracted,
                    attempts=tuple(attempts),
                    total_elapsed_seconds=total_elapsed,
                )
            except ArtifactDownloadError as err:
                elapsed = max(0.001, monotonic() - att_start)
                on_disk = part_zip.stat().st_size if part_zip.exists() else 0
                metric = AttemptMetric(
                    attempt=attempt,
                    succeeded=False,
                    bytes_downloaded=max(0, on_disk - resume_offset),
                    resumed_from=resume_offset,
                    elapsed_seconds=elapsed,
                    failure_kind=err.kind,
                    detail=str(err),
                )
                attempts.append(metric)
                last_error = err

                remaining_budget = max(0.0, overall_deadline - monotonic())
                total_hint = known_total_bytes if known_total_bytes is not None else meta.size_in_bytes
                progress = (
                    f"{on_disk / (1024 * 1024):.1f}/{total_hint / (1024 * 1024):.1f} MiB"
                    if total_hint is not None
                    else f"{on_disk / (1024 * 1024):.1f} MiB"
                )
                print(
                    f"artifact download {artifact_name!r}: attempt {attempt}/{max_attempts} failed "
                    f"[{err.kind.value}] after {elapsed:.1f}s (progress {progress}, "
                    f"{remaining_budget:.0f}s budget left): {err}",
                    file=out,
                    flush=True,
                )

                keep_partial = err.kind in RESUMABLE_FAILURES
                if not keep_partial:
                    part_zip.unlink(missing_ok=True)
                    known_total_bytes = None

                if err.kind not in RETRYABLE_FAILURES or attempt >= max_attempts or remaining_budget <= 1.0:
                    break

                delay = min(
                    backoff_initial_seconds * (backoff_multiplier ** (attempt - 1)),
                    backoff_max_seconds,
                    max(0.0, remaining_budget - 1.0),
                )
                next_offset = part_zip.stat().st_size if (keep_partial and part_zip.exists()) else 0
                resume_msg = (
                    f"resuming from {next_offset / (1024 * 1024):.1f} MiB"
                    if next_offset > 0
                    else "starting fresh from byte 0"
                )
                print(
                    f"artifact download {artifact_name!r}: retrying in {delay:.0f}s with a fresh SAS URL ({resume_msg})",
                    file=out,
                    flush=True,
                )
                sleep(delay)
    finally:
        part_zip.unlink(missing_ok=True)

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
    parser.add_argument("--total-timeout", type=float, default=DEFAULT_TOTAL_TIMEOUT_SECONDS)
    parser.add_argument("--socket-timeout", type=float, default=DEFAULT_SOCKET_TIMEOUT_SECONDS)
    parser.add_argument("--min-speed-bytes", type=int, default=DEFAULT_MIN_SPEED_BYTES_PER_SEC)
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
            total_timeout_seconds=args.total_timeout,
            socket_timeout_seconds=args.socket_timeout,
            min_speed_bytes_per_sec=args.min_speed_bytes,
            low_speed_window_seconds=args.low_speed_window,
        )
    except ArtifactDownloadError as err:
        print(f"✗ [{err.kind.value}] {err}", file=sys.stderr, flush=True)
        return 1
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
