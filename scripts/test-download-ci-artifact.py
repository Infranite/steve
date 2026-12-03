#!/usr/bin/env python3
"""Unit tests for `scripts/download-ci-artifact.py` total budget, budget-aware abort, Range resume, and security guards."""
from __future__ import annotations

import hashlib
import importlib.util
import io
import json
from pathlib import Path
import stat
import sys
import tempfile
import unittest
import urllib.error
import urllib.request
import zipfile

SCRIPT = Path(__file__).with_name("download-ci-artifact.py")
spec = importlib.util.spec_from_file_location("download_ci_artifact", SCRIPT)
assert spec is not None and spec.loader is not None
dl = importlib.util.module_from_spec(spec)
sys.modules[spec.name] = dl
spec.loader.exec_module(dl)

MIB = 1024 * 1024


def build_zip_bytes(entries: dict[str, bytes], *, symlink_entry: tuple[str, str] | None = None) -> bytes:
    buf = io.BytesIO()
    with zipfile.ZipFile(buf, "w", compression=zipfile.ZIP_STORED) as zf:
        for name, data in entries.items():
            zf.writestr(name, data)
        if symlink_entry is not None:
            info = zipfile.ZipInfo(symlink_entry[0])
            info.external_attr = (stat.S_IFLNK | 0o777) << 16
            zf.writestr(info, symlink_entry[1])
    return buf.getvalue()


class FakeClock:
    def __init__(self) -> None:
        self.now = 0.0
        self.sleeps: list[float] = []

    def monotonic(self) -> float:
        return self.now

    def sleep(self, seconds: float) -> None:
        self.sleeps.append(seconds)
        self.now += seconds


class FakeResponse:
    def __init__(
        self,
        chunks: list[tuple[float, bytes] | Exception],
        *,
        clock: FakeClock,
        url: str,
        status: int = 200,
        content_length: int | None = None,
        content_range: str | None = None,
    ) -> None:
        self._chunks = list(chunks)
        self._clock = clock
        self._url = url
        self.status = status
        total = sum(len(c[1]) for c in chunks if isinstance(c, tuple))
        self.headers: dict[str, str] = {"Content-Length": str(total if content_length is None else content_length)}
        if content_range is not None:
            self.headers["Content-Range"] = content_range

    def geturl(self) -> str:
        return self._url

    def read1(self, _size: int = -1) -> bytes:
        if not self._chunks:
            return b""
        nxt = self._chunks.pop(0)
        if isinstance(nxt, Exception):
            raise nxt
        dt, data = nxt
        self._clock.now += dt
        return data

    def read(self, size: int = -1) -> bytes:
        if size < 0:
            out = bytearray()
            while self._chunks:
                out.extend(self.read1(size))
            return bytes(out)
        return self.read1(size)

    def __enter__(self):
        return self

    def __exit__(self, *_exc):
        return False


class FakeOpener:
    def __init__(self, handler) -> None:
        self._handler = handler
        self.requests: list[urllib.request.Request] = []

    def open(self, req: urllib.request.Request, timeout: float = 0.0):
        self.requests.append(req)
        return self._handler(req, timeout)


def artifact_list_response(
    clock: FakeClock,
    *,
    artifact_id: int,
    name: str,
    zip_bytes: bytes,
    reported_size: int | None = None,
) -> FakeResponse:
    digest = "sha256:" + hashlib.sha256(zip_bytes).hexdigest()
    payload = json.dumps({
        "artifacts": [
            {"id": artifact_id - 1, "name": name, "expired": True, "size_in_bytes": 1},
            {
                "id": artifact_id,
                "name": name,
                "expired": False,
                "size_in_bytes": len(zip_bytes) if reported_size is None else reported_size,
                "digest": digest,
            },
        ]
    }).encode("utf-8")
    return FakeResponse([(0.1, payload)], clock=clock, url="https://api.github.com/repos/o/r/actions/runs/9/artifacts")


def parse_range_header(req: urllib.request.Request) -> int:
    raw = req.get_header("Range")
    if raw is None:
        return 0
    assert raw.startswith("bytes=") and raw.endswith("-"), raw
    return int(raw[len("bytes="):-1])


class DownloadCiArtifactTests(unittest.TestCase):
    def test_evaluate_transfer_speed_accepts_viable_4_98_mib_s_and_aborts_unviable_edge(self) -> None:
        archive_size = 2755 * MIB
        budget = dl.DEFAULT_TOTAL_TIMEOUT_SECONDS  # 780s (13 min)

        # Shard 4/4 real scenario: 4.98 MiB/s finishes 2,755 MiB in ~553s (< 780s budget) => MUST NOT abort.
        for elapsed in (45.0, 120.0, 300.0, 500.0):
            done = int(elapsed * 4.98 * MIB)
            dec = dl.evaluate_transfer_speed(
                rate_bytes_per_sec=4.98 * MIB,
                window_seconds=45.0,
                bytes_downloaded_total=done,
                expected_total_bytes=archive_size,
                remaining_budget_seconds=budget - elapsed,
                min_speed_bytes_per_sec=dl.DEFAULT_MIN_SPEED_BYTES_PER_SEC,
                can_retry=True,
            )
            self.assertFalse(dec.abort, f"unexpected abort at t={elapsed}s: {dec.reason}")

        # #905 degraded edge scenario: 2.56 MiB/s cannot finish 2,640 MiB in 735s (needs >= 3.59 MiB/s) => abort while retries remain.
        dec_slow = dl.evaluate_transfer_speed(
            rate_bytes_per_sec=2.56 * MIB,
            window_seconds=45.0,
            bytes_downloaded_total=int(45.0 * 2.56 * MIB),
            expected_total_bytes=archive_size,
            remaining_budget_seconds=budget - 45.0,
            min_speed_bytes_per_sec=dl.DEFAULT_MIN_SPEED_BYTES_PER_SEC,
            can_retry=True,
        )
        self.assertTrue(dec_slow.abort)
        self.assertIn("cannot finish remaining", dec_slow.reason)

        # Same 2.56 MiB/s on the FINAL attempt (can_retry=False) stays above 1 MiB/s stall floor => MUST NOT abort early.
        dec_final = dl.evaluate_transfer_speed(
            rate_bytes_per_sec=2.56 * MIB,
            window_seconds=45.0,
            bytes_downloaded_total=int(45.0 * 2.56 * MIB),
            expected_total_bytes=archive_size,
            remaining_budget_seconds=budget - 45.0,
            min_speed_bytes_per_sec=dl.DEFAULT_MIN_SPEED_BYTES_PER_SEC,
            can_retry=False,
        )
        self.assertFalse(dec_final.abort)

        # Hard stall (< 1 MiB/s) MUST abort even on the final attempt.
        dec_stall = dl.evaluate_transfer_speed(
            rate_bytes_per_sec=0.5 * MIB,
            window_seconds=45.0,
            bytes_downloaded_total=int(45.0 * 0.5 * MIB),
            expected_total_bytes=archive_size,
            remaining_budget_seconds=budget - 45.0,
            min_speed_bytes_per_sec=dl.DEFAULT_MIN_SPEED_BYTES_PER_SEC,
            can_retry=False,
        )
        self.assertTrue(dec_stall.abort)
        self.assertIn("abnormal stall floor", dec_stall.reason)

    def test_happy_path_verifies_sha256_and_extracts_expected_file(self) -> None:
        clock = FakeClock()
        payload = b"ZSTD_ARCHIVE_CONTENT" * 100
        zip_bytes = build_zip_bytes({"rust-test-archive.tar.zst": payload})

        def handle(req, _timeout):
            if "/artifacts?" in req.full_url:
                return artifact_list_response(clock, artifact_id=501, name="rust-archive-ubuntu-22.04", zip_bytes=zip_bytes)
            self.assertTrue(req.full_url.endswith("/actions/artifacts/501/zip"))
            self.assertIsNone(req.get_header("Range"))
            return FakeResponse(
                [(0.5, zip_bytes)],
                clock=clock,
                url="https://productionresultssa0.blob.core.windows.net/blob/501?sig=SECRET",
            )

        with tempfile.TemporaryDirectory() as tmp:
            dest = Path(tmp)
            buf = io.StringIO()
            res = dl.download_artifact(
                api_base="https://api.github.com",
                repository="o/r",
                run_id=9,
                artifact_name="rust-archive-ubuntu-22.04",
                dest_dir=dest,
                token="tok",
                expect_file="rust-test-archive.tar.zst",
                opener=FakeOpener(handle),
                monotonic=clock.monotonic,
                sleep=clock.sleep,
                out=buf,
            )
            self.assertEqual(res.artifact.artifact_id, 501)
            self.assertEqual(res.extracted_files, ("rust-test-archive.tar.zst",))
            self.assertEqual(len(res.attempts), 1)
            self.assertTrue(res.attempts[0].succeeded)
            self.assertEqual(res.attempts[0].resumed_from, 0)
            self.assertEqual((dest / "rust-test-archive.tar.zst").read_bytes(), payload)
            self.assertNotIn("SECRET", buf.getvalue())

    def test_budget_aware_abort_preserves_progress_and_resumes_via_range(self) -> None:
        clock = FakeClock()
        # 24 MiB ZIP payload, 4s total budget, 2s rolling window:
        # Attempt 1 runs at 2 MiB/s (> 1 MiB/s hard floor, but remaining 20 MiB in 2s needs 10 MiB/s) -> aborts at 4 MiB.
        # Attempt 2 resumes from byte 4 MiB via HTTP Range (206 Partial Content) at 20 MiB/s and finishes cleanly!
        payload = bytes(range(256)) * (24 * 4096)
        zip_bytes = build_zip_bytes({"rust-test-archive.tar.zst": payload})
        total_len = len(zip_bytes)
        zip_calls = 0
        seen_ranges: list[int] = []

        def handle(req, _timeout):
            nonlocal zip_calls
            if "/artifacts?" in req.full_url:
                return artifact_list_response(clock, artifact_id=77, name="rust-archive-ubuntu-22.04", zip_bytes=zip_bytes)
            zip_calls += 1
            offset = parse_range_header(req)
            seen_ranges.append(offset)
            if zip_calls == 1:
                self.assertEqual(offset, 0)
                # Stream 1 MiB every 0.5s (= 2 MiB/s): after 2s window (4 MiB written), remaining ~20 MiB cannot fit in 2s.
                chunks = [(0.5, zip_bytes[i : i + MIB]) for i in range(0, total_len, MIB)]
                return FakeResponse(
                    chunks,
                    clock=clock,
                    url="https://productionresultssa1.blob.core.windows.net/slow",
                    content_length=total_len,
                )
            self.assertGreater(offset, 0)
            tail = zip_bytes[offset:]
            return FakeResponse(
                [(0.5, tail)],
                clock=clock,
                url="https://productionresultssa2.blob.core.windows.net/fast",
                status=206,
                content_length=len(tail),
                content_range=f"bytes {offset}-{total_len - 1}/{total_len}",
            )

        with tempfile.TemporaryDirectory() as tmp:
            dest = Path(tmp)
            buf = io.StringIO()
            res = dl.download_artifact(
                api_base="https://api.github.com",
                repository="o/r",
                run_id=9,
                artifact_name="rust-archive-ubuntu-22.04",
                dest_dir=dest,
                token="tok",
                expect_file="rust-test-archive.tar.zst",
                max_attempts=3,
                total_timeout_seconds=10.0,
                low_speed_window_seconds=2.0,
                backoff_initial_seconds=1.0,
                opener=FakeOpener(handle),
                monotonic=clock.monotonic,
                sleep=clock.sleep,
                out=buf,
            )
            self.assertEqual(len(res.attempts), 2)
            self.assertEqual(res.attempts[0].failure_kind, dl.DownloadFailureKind.LOW_SPEED_ABORT)
            self.assertEqual(res.attempts[0].resumed_from, 0)
            self.assertGreater(res.attempts[0].bytes_downloaded, 0)
            self.assertTrue(res.attempts[1].succeeded)
            self.assertEqual(res.attempts[1].resumed_from, res.attempts[0].bytes_downloaded)
            self.assertEqual(seen_ranges, [0, res.attempts[0].bytes_downloaded])
            self.assertEqual(clock.sleeps, [1.0])
            self.assertEqual((dest / "rust-test-archive.tar.zst").read_bytes(), payload)
            self.assertEqual(list(dest.glob("*.part")), [])
            self.assertIn("resumed from", buf.getvalue())

    def test_viable_streaming_4_98_mib_s_finishes_on_first_attempt(self) -> None:
        """Regression for PR #912 shard 4/4: steady 4.98 MiB/s finishes well within budget without aborting."""
        clock = FakeClock()
        # 25 MiB ZIP streamed at ~4.98 MiB/s across a 5s rolling window with a 10s total budget:
        # 25 MiB / 4.98 MiB/s ~= 5.02s < 10s budget -> must complete on attempt 1 with 0 aborts.
        payload = bytes(range(256)) * (25 * 4096)
        zip_bytes = build_zip_bytes({"rust-test-archive.tar.zst": payload})
        total_len = len(zip_bytes)
        chunk_bytes = int(2.49 * MIB)  # 2.49 MiB per 0.5s = 4.98 MiB/s

        def handle(req, _timeout):
            if "/artifacts?" in req.full_url:
                return artifact_list_response(clock, artifact_id=76, name="rust-archive-ubuntu-22.04", zip_bytes=zip_bytes)
            chunks = [(0.5, zip_bytes[i : i + chunk_bytes]) for i in range(0, total_len, chunk_bytes)]
            return FakeResponse(
                chunks,
                clock=clock,
                url="https://productionresultssa4.blob.core.windows.net/498",
                content_length=total_len,
            )

        with tempfile.TemporaryDirectory() as tmp:
            dest = Path(tmp)
            res = dl.download_artifact(
                api_base="https://api.github.com",
                repository="o/r",
                run_id=9,
                artifact_name="rust-archive-ubuntu-22.04",
                dest_dir=dest,
                token="tok",
                expect_file="rust-test-archive.tar.zst",
                max_attempts=5,
                total_timeout_seconds=10.0,
                low_speed_window_seconds=2.0,
                opener=FakeOpener(handle),
                monotonic=clock.monotonic,
                sleep=clock.sleep,
                out=io.StringIO(),
            )
            self.assertEqual(len(res.attempts), 1)
            self.assertTrue(res.attempts[0].succeeded)
            self.assertEqual(res.attempts[0].resumed_from, 0)
            self.assertEqual((dest / "rust-test-archive.tar.zst").read_bytes(), payload)

    def test_final_attempt_never_aborts_above_stall_floor_and_succeeds(self) -> None:
        clock = FakeClock()
        payload = bytes(range(256)) * (12 * 4096)  # 12 MiB (> 6s * 1.5 MiB/s)
        zip_bytes = build_zip_bytes({"rust-test-archive.tar.zst": payload})
        total_len = len(zip_bytes)
        zip_calls = 0

        def handle(req, _timeout):
            nonlocal zip_calls
            if "/artifacts?" in req.full_url:
                return artifact_list_response(clock, artifact_id=78, name="rust-archive-ubuntu-22.04", zip_bytes=zip_bytes)
            zip_calls += 1
            offset = parse_range_header(req)
            if zip_calls == 1:
                # 1.5 MiB/s (> 1 MiB/s stall floor, but remaining 9 MiB in 3.9s needs 2.31 MiB/s) -> aborts on attempt 1/2.
                chunks = [(1.0, zip_bytes[i : i + int(1.5 * MIB)]) for i in range(0, total_len, int(1.5 * MIB))]
                return FakeResponse(chunks, clock=clock, url="https://a.blob.core.windows.net/1", content_length=total_len)
            # Attempt 2/2 (FINAL attempt): runs at 1.5 MiB/s for 2s (would miss budget if rate stayed constant)
            # then speeds up and delivers the rest in 0.5s within the 6s total budget. Must NOT be killed early!
            tail = zip_bytes[offset:]
            mid = min(len(tail), int(3.0 * MIB))
            half = mid // 2
            chunks = [(1.0, tail[:half]), (1.0, tail[half:mid]), (0.5, tail[mid:])]
            return FakeResponse(
                chunks,
                clock=clock,
                url="https://a.blob.core.windows.net/2",
                status=206,
                content_length=len(tail),
                content_range=f"bytes {offset}-{total_len - 1}/{total_len}",
            )

        with tempfile.TemporaryDirectory() as tmp:
            dest = Path(tmp)
            res = dl.download_artifact(
                api_base="https://api.github.com",
                repository="o/r",
                run_id=9,
                artifact_name="rust-archive-ubuntu-22.04",
                dest_dir=dest,
                token="tok",
                expect_file="rust-test-archive.tar.zst",
                max_attempts=2,
                total_timeout_seconds=6.0,
                low_speed_window_seconds=2.0,
                backoff_initial_seconds=0.5,
                opener=FakeOpener(handle),
                monotonic=clock.monotonic,
                sleep=clock.sleep,
                out=io.StringIO(),
            )
            self.assertEqual(len(res.attempts), 2)
            self.assertEqual(res.attempts[0].failure_kind, dl.DownloadFailureKind.LOW_SPEED_ABORT)
            self.assertTrue(res.attempts[1].succeeded)
            self.assertEqual((dest / "rust-test-archive.tar.zst").read_bytes(), payload)

    def test_hard_stall_below_min_speed_aborts_even_on_final_attempt(self) -> None:
        clock = FakeClock()
        zip_bytes = build_zip_bytes({"rust-test-archive.tar.zst": b"STALL" * 1000})

        def handle(req, _timeout):
            if "/artifacts?" in req.full_url:
                return artifact_list_response(clock, artifact_id=79, name="rust-archive-ubuntu-22.04", zip_bytes=zip_bytes)
            # 10 KiB every 5s (~2 KiB/s << 1 MiB/s hard stall floor).
            slow_chunks = [(5.0, b"x" * 10_000) for _ in range(30)]
            return FakeResponse(
                slow_chunks,
                clock=clock,
                url="https://productionresultssa1.blob.core.windows.net/stalled",
                content_length=10_000 * 30,
            )

        with tempfile.TemporaryDirectory() as tmp:
            with self.assertRaises(dl.ArtifactDownloadError) as ctx:
                dl.download_artifact(
                    api_base="https://api.github.com",
                    repository="o/r",
                    run_id=9,
                    artifact_name="rust-archive-ubuntu-22.04",
                    dest_dir=Path(tmp),
                    token="tok",
                    max_attempts=1,
                    total_timeout_seconds=780.0,
                    opener=FakeOpener(handle),
                    monotonic=clock.monotonic,
                    sleep=clock.sleep,
                    out=io.StringIO(),
                )
            self.assertEqual(ctx.exception.kind, dl.DownloadFailureKind.LOW_SPEED_ABORT)
            self.assertLess(clock.now, 60.0)

    def test_truncated_stream_resumes_and_integrity_mismatch_resets_partial(self) -> None:
        clock = FakeClock()
        payload = b"INTEGRITY_RESUME_TEST" * 500
        zip_bytes = build_zip_bytes({"rust-test-archive.tar.zst": payload})
        total_len = len(zip_bytes)
        split = total_len // 2
        zip_calls = 0
        seen_ranges: list[int] = []

        def handle(req, _timeout):
            nonlocal zip_calls
            if "/artifacts?" in req.full_url:
                return artifact_list_response(clock, artifact_id=88, name="rust-archive-ubuntu-22.04", zip_bytes=zip_bytes)
            zip_calls += 1
            offset = parse_range_header(req)
            seen_ranges.append(offset)
            if zip_calls == 1:
                # Truncated stream: server sends first half and closes early -> TRUNCATED_STREAM (keeps `.part`).
                return FakeResponse(
                    [(0.1, zip_bytes[:split])],
                    clock=clock,
                    url="https://a.blob.core.windows.net/1",
                    content_length=total_len,
                )
            if zip_calls == 2:
                # Resumes at `split`, but serves corrupted tail -> full-file SHA-256 mismatch -> INTEGRITY_ERROR (drops `.part`).
                corrupt_tail = b"\xff" * (total_len - split)
                return FakeResponse(
                    [(0.1, corrupt_tail)],
                    clock=clock,
                    url="https://a.blob.core.windows.net/2",
                    status=206,
                    content_length=len(corrupt_tail),
                    content_range=f"bytes {split}-{total_len - 1}/{total_len}",
                )
            # Attempt 3 must restart cleanly from byte 0 (no Range header).
            return FakeResponse(
                [(0.1, zip_bytes)],
                clock=clock,
                url="https://a.blob.core.windows.net/3",
            )

        with tempfile.TemporaryDirectory() as tmp:
            dest = Path(tmp)
            res = dl.download_artifact(
                api_base="https://api.github.com",
                repository="o/r",
                run_id=9,
                artifact_name="rust-archive-ubuntu-22.04",
                dest_dir=dest,
                token="tok",
                expect_file="rust-test-archive.tar.zst",
                max_attempts=3,
                opener=FakeOpener(handle),
                monotonic=clock.monotonic,
                sleep=clock.sleep,
                out=io.StringIO(),
            )
            self.assertEqual(
                [a.failure_kind for a in res.attempts],
                [dl.DownloadFailureKind.TRUNCATED_STREAM, dl.DownloadFailureKind.INTEGRITY_ERROR, None],
            )
            self.assertEqual(seen_ranges, [0, split, 0])
            self.assertEqual((dest / "rust-test-archive.tar.zst").read_bytes(), payload)

    def test_range_416_and_200_fallback_recover_cleanly(self) -> None:
        clock = FakeClock()
        payload = b"FALLBACK_OK" * 300
        zip_bytes = build_zip_bytes({"rust-test-archive.tar.zst": payload})
        total_len = len(zip_bytes)
        split = total_len // 3
        zip_calls = 0

        def handle(req, _timeout):
            nonlocal zip_calls
            if "/artifacts?" in req.full_url:
                return artifact_list_response(clock, artifact_id=89, name="rust-archive-ubuntu-22.04", zip_bytes=zip_bytes)
            zip_calls += 1
            if zip_calls == 1:
                return FakeResponse(
                    [(0.1, zip_bytes[:split]), ConnectionResetError("reset")],
                    clock=clock,
                    url="https://a.blob.core.windows.net/1",
                    content_length=total_len,
                )
            if zip_calls == 2:
                self.assertEqual(parse_range_header(req), split)
                raise urllib.error.HTTPError(req.full_url, 416, "Range Not Satisfiable", {}, io.BytesIO(b""))
            if zip_calls == 3:
                # Fresh start after 416; fail again mid-way so attempt 4 can test server returning 200 OK to Range.
                self.assertEqual(parse_range_header(req), 0)
                return FakeResponse(
                    [(0.1, zip_bytes[:split]), ConnectionResetError("reset2")],
                    clock=clock,
                    url="https://a.blob.core.windows.net/3",
                    content_length=total_len,
                )
            # Server ignores Range and responds 200 OK with full ZIP -> must overwrite `.part` from 0.
            self.assertEqual(parse_range_header(req), split)
            return FakeResponse([(0.1, zip_bytes)], clock=clock, url="https://a.blob.core.windows.net/4", status=200)

        with tempfile.TemporaryDirectory() as tmp:
            dest = Path(tmp)
            res = dl.download_artifact(
                api_base="https://api.github.com",
                repository="o/r",
                run_id=9,
                artifact_name="rust-archive-ubuntu-22.04",
                dest_dir=dest,
                token="tok",
                expect_file="rust-test-archive.tar.zst",
                max_attempts=4,
                opener=FakeOpener(handle),
                monotonic=clock.monotonic,
                sleep=clock.sleep,
                out=io.StringIO(),
            )
            self.assertEqual(
                [a.failure_kind for a in res.attempts],
                [
                    dl.DownloadFailureKind.NETWORK_ERROR,
                    dl.DownloadFailureKind.RANGE_MISMATCH,
                    dl.DownloadFailureKind.NETWORK_ERROR,
                    None,
                ],
            )
            self.assertEqual(res.attempts[-1].resumed_from, 0)
            self.assertEqual((dest / "rust-test-archive.tar.zst").read_bytes(), payload)

    def test_total_timeout_stops_immediately_without_retrying(self) -> None:
        clock = FakeClock()
        zip_bytes = build_zip_bytes({"rust-test-archive.tar.zst": b"X" * 1024})
        zip_calls = 0

        def handle(req, _timeout):
            nonlocal zip_calls
            if "/artifacts?" in req.full_url:
                return artifact_list_response(clock, artifact_id=90, name="rust-archive-ubuntu-22.04", zip_bytes=zip_bytes)
            zip_calls += 1
            return FakeResponse(
                [(35.0, b"a" * 512), (35.0, b"b" * 512)],
                clock=clock,
                url="https://a.blob.core.windows.net/timeout",
                content_length=1024,
            )

        with tempfile.TemporaryDirectory() as tmp:
            with self.assertRaises(dl.ArtifactDownloadError) as ctx:
                dl.download_artifact(
                    api_base="https://api.github.com",
                    repository="o/r",
                    run_id=9,
                    artifact_name="rust-archive-ubuntu-22.04",
                    dest_dir=Path(tmp),
                    token="tok",
                    max_attempts=5,
                    total_timeout_seconds=60.0,
                    min_speed_bytes_per_sec=0,
                    low_speed_window_seconds=0.0,
                    opener=FakeOpener(handle),
                    monotonic=clock.monotonic,
                    sleep=clock.sleep,
                    out=io.StringIO(),
                )
            self.assertEqual(ctx.exception.kind, dl.DownloadFailureKind.TOTAL_TIMEOUT)
            self.assertEqual(zip_calls, 1)
            self.assertEqual(clock.sleeps, [])

    def test_terminal_403_does_not_retry(self) -> None:
        clock = FakeClock()
        zip_bytes = build_zip_bytes({"rust-test-archive.tar.zst": b"X"})
        zip_calls = 0

        def handle(req, _timeout):
            nonlocal zip_calls
            if "/artifacts?" in req.full_url:
                return artifact_list_response(clock, artifact_id=12, name="rust-archive-ubuntu-22.04", zip_bytes=zip_bytes)
            zip_calls += 1
            raise urllib.error.HTTPError(req.full_url, 403, "Forbidden", {}, io.BytesIO(b""))

        with tempfile.TemporaryDirectory() as tmp:
            with self.assertRaises(dl.ArtifactDownloadError) as ctx:
                dl.download_artifact(
                    api_base="https://api.github.com",
                    repository="o/r",
                    run_id=9,
                    artifact_name="rust-archive-ubuntu-22.04",
                    dest_dir=Path(tmp),
                    token="bad",
                    opener=FakeOpener(handle),
                    monotonic=clock.monotonic,
                    sleep=clock.sleep,
                    out=io.StringIO(),
                )
            self.assertEqual(ctx.exception.kind, dl.DownloadFailureKind.HTTP_TERMINAL)
            self.assertEqual(zip_calls, 1)
            self.assertEqual(clock.sleeps, [])

    def test_redirect_strips_auth_preserves_range_and_rejects_untrusted_hosts_and_zip_traversal(self) -> None:
        handler = dl.ArtifactRedirectHandler(api_host="api.github.com")
        orig = urllib.request.Request(
            "https://api.github.com/repos/o/r/actions/artifacts/1/zip",
            headers={
                "Authorization": "Bearer secret-token",
                "X-GitHub-Api-Version": "2022-11-28",
                "Accept": "application/vnd.github+json",
                "Range": "bytes=1048576-",
            },
        )
        redirected = handler.redirect_request(
            orig,
            io.BytesIO(),
            302,
            "Found",
            {},
            "https://productionresultssa0.blob.core.windows.net/container/file.zip?sig=xyz",
        )
        assert redirected is not None
        all_hdrs = {k.lower(): v for k, v in (*redirected.headers.items(), *redirected.unredirected_hdrs.items())}
        self.assertNotIn("authorization", all_hdrs)
        self.assertNotIn("x-github-api-version", all_hdrs)
        self.assertNotIn("accept", all_hdrs)
        self.assertEqual(all_hdrs.get("range"), "bytes=1048576-")

        for bad_url in (
            "http://productionresultssa0.blob.core.windows.net/file.zip",
            "https://evil.example.com/file.zip?sig=SECRET_LEAK",
            "https://blob.core.windows.net/file.zip",
        ):
            with self.subTest(bad_url=bad_url):
                with self.assertRaises(dl.ArtifactDownloadError) as ctx:
                    dl.validate_artifact_url(bad_url, api_host="api.github.com")
                self.assertEqual(ctx.exception.kind, dl.DownloadFailureKind.SECURITY_ERROR)
                self.assertNotIn("SECRET_LEAK", str(ctx.exception))

        # Safe ZIP extraction refuses `..` traversal and symlinks.
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            z_trav = root / "trav.zip"
            z_trav.write_bytes(build_zip_bytes({"../escape.txt": b"bad"}))
            with self.assertRaises(dl.ArtifactDownloadError) as ctx_t:
                dl._safe_extract_zip(z_trav, root / "out1", expect_file=None)
            self.assertEqual(ctx_t.exception.kind, dl.DownloadFailureKind.SECURITY_ERROR)

            z_sym = root / "sym.zip"
            z_sym.write_bytes(build_zip_bytes({}, symlink_entry=("link", "/etc/passwd")))
            with self.assertRaises(dl.ArtifactDownloadError) as ctx_s:
                dl._safe_extract_zip(z_sym, root / "out2", expect_file=None)
            self.assertEqual(ctx_s.exception.kind, dl.DownloadFailureKind.SECURITY_ERROR)


if __name__ == "__main__":
    unittest.main()
