#!/usr/bin/env python3
"""Unit tests for scripts/macos-runner-watchdog.py."""
from __future__ import annotations

import importlib.util
import io
from pathlib import Path
import sys
import unittest
import urllib.error

sys.dont_write_bytecode = True

SCRIPT = Path(__file__).with_name("macos-runner-watchdog.py")
spec = importlib.util.spec_from_file_location("macos_runner_watchdog", SCRIPT)
assert spec is not None and spec.loader is not None
wd = importlib.util.module_from_spec(spec)
sys.modules[spec.name] = wd
spec.loader.exec_module(wd)


def make_job(job_id: int, name: str, status: str, conclusion: str | None = None) -> dict:
    return {"id": job_id, "name": name, "status": status, "conclusion": conclusion}


class FakeClock:
    def __init__(self, start: float = 0.0) -> None:
        self.now = start

    def monotonic(self) -> float:
        return self.now

    def sleep(self, seconds: float) -> None:
        self.now += seconds


class WatchdogTests(unittest.TestCase):
    def test_cancels_run_and_emits_marker_when_stage1_queued_past_threshold(self) -> None:
        clock = FakeClock()
        calls: list[tuple[str, str]] = []
        buf = io.StringIO()

        def call(path: str, method: str = "GET"):
            calls.append((method, path))
            if path == "actions/runs/42":
                return {"id": 42, "status": "in_progress"}
            if "/jobs?" in path:
                return {
                    "total_count": 2,
                    "jobs": [
                        make_job(1, "rust-build (macos-15)", "queued"),
                        make_job(2, "macOS runner watchdog", "in_progress"),
                    ],
                }
            return None

        res = wd.watch(
            call,
            42,
            1,
            ["rust-build (macos-15)", "rust-test (macos-15,"],
            queue_timeout_s=480,
            poll_interval_s=60,
            cancel_flush_s=0,
            monotonic=clock.monotonic,
            sleep=clock.sleep,
            out=buf,
        )
        self.assertEqual(res.outcome, wd.WatchdogOutcome.TIMED_OUT_CANCELLED)
        self.assertEqual(res.timed_out_job, "rust-build (macos-15)")
        self.assertGreaterEqual(res.waited_seconds or 0, 480)
        self.assertIn(("POST", "actions/runs/42/cancel"), calls)
        self.assertEqual(buf.getvalue().count(f"::error::{wd.WATCHDOG_CANCEL_MARKER}:"), 1)

    def test_retries_cancel_api_after_502_and_oserror_without_duplicating_marker(self) -> None:
        clock = FakeClock()
        calls: list[tuple[str, str]] = []
        buf = io.StringIO()
        cancel_attempts = 0

        def call(path: str, method: str = "GET"):
            nonlocal cancel_attempts
            calls.append((method, path))
            if method == "POST" and path == "actions/runs/55/cancel":
                cancel_attempts += 1
                if cancel_attempts == 1:
                    raise urllib.error.HTTPError(path, 502, "Bad Gateway", {}, None)
                if cancel_attempts == 2:
                    raise OSError("connection reset")
                return {}
            if path == "actions/runs/55":
                return {"id": 55, "status": "in_progress"}
            if "/jobs?" in path:
                return {
                    "total_count": 2,
                    "jobs": [
                        make_job(1, "rust-build (macos-15)", "queued"),
                        make_job(2, "macOS runner watchdog", "in_progress"),
                    ],
                }
            return None

        res = wd.watch(
            call,
            55,
            1,
            ["rust-build (macos-15)", "rust-test (macos-15,"],
            queue_timeout_s=120,
            poll_interval_s=60,
            cancel_flush_s=0,
            monotonic=clock.monotonic,
            sleep=clock.sleep,
            out=buf,
        )
        self.assertEqual(res.outcome, wd.WatchdogOutcome.TIMED_OUT_CANCELLED)
        self.assertEqual(cancel_attempts, 3)
        self.assertEqual(buf.getvalue().count(f"::error::{wd.WATCHDOG_CANCEL_MARKER}:"), 1)
        self.assertIn("transient cancel API error", buf.getvalue())

    def test_treats_cancel_409_conflict_as_cancelled(self) -> None:
        clock = FakeClock()
        buf = io.StringIO()

        def call(path: str, method: str = "GET"):
            if method == "POST" and path == "actions/runs/56/cancel":
                raise urllib.error.HTTPError(path, 409, "Conflict", {}, None)
            if path == "actions/runs/56":
                return {"id": 56, "status": "in_progress"}
            if "/jobs?" in path:
                return {"total_count": 1, "jobs": [make_job(1, "rust-build (macos-15)", "queued")]}
            return None

        res = wd.watch(
            call,
            56,
            1,
            ["rust-build (macos-15)", "rust-test (macos-15,"],
            queue_timeout_s=60,
            poll_interval_s=60,
            cancel_flush_s=0,
            monotonic=clock.monotonic,
            sleep=clock.sleep,
            out=buf,
        )
        self.assertEqual(res.outcome, wd.WatchdogOutcome.TIMED_OUT_CANCELLED)
        self.assertIn("409 Conflict", buf.getvalue())

    def test_exits_cleanly_once_final_stage_acquires_runner(self) -> None:
        clock = FakeClock()
        calls: list[tuple[str, str]] = []
        buf = io.StringIO()
        snapshots = [
            [make_job(1, "rust-build (macos-15)", "queued")],
            [make_job(1, "rust-build (macos-15)", "in_progress"), make_job(2, "rust-test (macos-15, 1/1)", "waiting")],
            [make_job(1, "rust-build (macos-15)", "completed", "success"), make_job(2, "rust-test (macos-15, 1/1)", "queued")],
            [make_job(1, "rust-build (macos-15)", "completed", "success"), make_job(2, "rust-test (macos-15, 1/1)", "in_progress")],
        ]
        idx = 0

        def call(path: str, method: str = "GET"):
            nonlocal idx
            calls.append((method, path))
            if path == "actions/runs/42":
                return {"id": 42, "status": "in_progress"}
            if "/jobs?" in path:
                snap = snapshots[min(idx, len(snapshots) - 1)]
                idx += 1
                return {"total_count": len(snap), "jobs": snap}
            return None

        res = wd.watch(
            call,
            42,
            1,
            ["rust-build (macos-15)", "rust-test (macos-15,"],
            queue_timeout_s=480,
            poll_interval_s=60,
            cancel_flush_s=0,
            monotonic=clock.monotonic,
            sleep=clock.sleep,
            out=buf,
        )
        self.assertEqual(res.outcome, wd.WatchdogOutcome.ALL_ACQUIRED)
        self.assertNotIn("POST", [m for m, _ in calls])

    def test_cancels_when_stage2_stalls_after_stage1_succeeded(self) -> None:
        clock = FakeClock()
        calls: list[tuple[str, str]] = []
        buf = io.StringIO()
        poll = 0

        def call(path: str, method: str = "GET"):
            nonlocal poll
            calls.append((method, path))
            if path == "actions/runs/77":
                return {"id": 77, "status": "in_progress"}
            if "/jobs?" in path:
                poll += 1
                if poll <= 2:
                    jobs = [
                        make_job(1, "rust-build (macos-15)", "in_progress"),
                        make_job(2, "rust-test (macos-15, 1/1)", "waiting"),
                    ]
                else:
                    jobs = [
                        make_job(1, "rust-build (macos-15)", "completed", "success"),
                        make_job(2, "rust-test (macos-15, 1/1)", "queued"),
                    ]
                return {"total_count": len(jobs), "jobs": jobs}
            return None

        res = wd.watch(
            call,
            77,
            1,
            ["rust-build (macos-15)", "rust-test (macos-15,"],
            queue_timeout_s=300,
            poll_interval_s=60,
            cancel_flush_s=0,
            monotonic=clock.monotonic,
            sleep=clock.sleep,
            out=buf,
        )
        self.assertEqual(res.outcome, wd.WatchdogOutcome.TIMED_OUT_CANCELLED)
        self.assertEqual(res.timed_out_job, "rust-test (macos-15, 1/1)")
        self.assertIn(("POST", "actions/runs/77/cancel"), calls)

    def test_stops_cleanly_when_stage1_fails_or_api_errors_transiently(self) -> None:
        clock = FakeClock()
        calls: list[tuple[str, str]] = []
        buf = io.StringIO()
        attempt_n = 0

        def call(path: str, method: str = "GET"):
            nonlocal attempt_n
            calls.append((method, path))
            attempt_n += 1
            if attempt_n == 1:
                raise OSError("temporary network blip")
            if path == "actions/runs/99":
                return {"id": 99, "status": "in_progress"}
            if "/jobs?" in path:
                return {"total_count": 1, "jobs": [make_job(1, "rust-build (macos-15)", "completed", "failure")]}
            return None

        res = wd.watch(
            call,
            99,
            1,
            ["rust-build (macos-15)", "rust-test (macos-15,"],
            queue_timeout_s=300,
            poll_interval_s=20,
            cancel_flush_s=0,
            monotonic=clock.monotonic,
            sleep=clock.sleep,
            out=buf,
        )
        self.assertEqual(res.outcome, wd.WatchdogOutcome.UPSTREAM_FAILED)
        self.assertNotIn("POST", [m for m, _ in calls])
        self.assertIn("transient API error", buf.getvalue())

    def test_exits_immediately_when_other_job_failed_and_stage2_skipped_unexpanded(self) -> None:
        clock = FakeClock()
        calls: list[tuple[str, str]] = []
        buf = io.StringIO()

        def call(path: str, method: str = "GET"):
            calls.append((method, path))
            if path == "actions/runs/88":
                return {"id": 88, "status": "in_progress"}
            if "/jobs?" in path:
                return {
                    "total_count": 4,
                    "jobs": [
                        make_job(1, "web", "completed", "failure"),
                        make_job(2, "build (aarch64-apple-darwin)", "completed", "success"),
                        make_job(3, "package", "completed", "skipped"),
                        make_job(4, "macOS runner watchdog", "in_progress"),
                    ],
                }
            return None

        res = wd.watch(
            call,
            88,
            1,
            ["build (aarch64-apple-darwin)", "package (aarch64-apple-darwin)"],
            queue_timeout_s=300,
            poll_interval_s=20,
            cancel_flush_s=0,
            monotonic=clock.monotonic,
            sleep=clock.sleep,
            out=buf,
        )
        self.assertEqual(res.outcome, wd.WatchdogOutcome.UPSTREAM_FAILED)
        self.assertEqual(clock.now, 0.0)
        self.assertNotIn("POST", [m for m, _ in calls])

    def test_waits_through_slow_matrix_expansion_before_watching_stage2(self) -> None:
        # Stage 1 and all other jobs succeeded, and stage 2 takes 3 polls (60s) to appear ->
        # watchdog must NOT exit early before WATCHDOG_IDLE_EXIT_POLLS (5) and must keep watching stage 2.
        clock = FakeClock()
        calls: list[tuple[str, str]] = []
        buf = io.StringIO()
        poll = 0

        def call(path: str, method: str = "GET"):
            nonlocal poll
            calls.append((method, path))
            if path == "actions/runs/91":
                return {"id": 91, "status": "in_progress"}
            if "/jobs?" in path:
                poll += 1
                base = [
                    make_job(1, "web", "completed", "success"),
                    make_job(2, "build (aarch64-apple-darwin)", "completed", "success"),
                    make_job(4, "macOS runner watchdog", "in_progress"),
                ]
                if poll >= 4:
                    base.append(make_job(3, "package (aarch64-apple-darwin)", "queued"))
                return {"total_count": len(base), "jobs": base}
            return None

        res = wd.watch(
            call,
            91,
            1,
            ["build (aarch64-apple-darwin)", "package (aarch64-apple-darwin)"],
            queue_timeout_s=60,
            poll_interval_s=20,
            cancel_flush_s=0,
            monotonic=clock.monotonic,
            sleep=clock.sleep,
            out=buf,
        )
        self.assertEqual(res.outcome, wd.WatchdogOutcome.TIMED_OUT_CANCELLED)
        self.assertEqual(res.timed_out_job, "package (aarch64-apple-darwin)")
        self.assertIn(("POST", "actions/runs/91/cancel"), calls)


if __name__ == "__main__":
    unittest.main()
