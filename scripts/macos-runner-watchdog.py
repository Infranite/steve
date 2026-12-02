#!/usr/bin/env python3
"""Watch self-hosted macOS jobs in the current workflow run and cancel if queued too long.

When a run selects a self-hosted macOS runner (`macos_self_hosted == 'true'`), the
runner can still go offline right after selection or between stages (`rust-build` ->
`rust-test`, or `build` -> `package`). This watchdog runs on an Ubuntu runner in the
same workflow run, polls the attempt's jobs via `GITHUB_TOKEN` (`actions: write`),
and exits 0 as soon as every watched macOS stage has acquired a runner (or an earlier
stage failed/skipped).

If any watched job stays continuously in `status == "queued"` longer than
`WATCHDOG_QUEUE_TIMEOUT_SECONDS` (8 minutes), the watchdog emits a structured
`::error::STEVE_MACOS_WATCHDOG_CANCEL: ...` annotation once and retries
`POST /actions/runs/{run_id}/cancel` until accepted (or 409/run completed) so
`ci-rerun.yml` / `release-rerun.yml` (`scripts/rerun-unacquired.py`) triggers a
full rerun that falls back to GitHub-hosted `macos-15`.

Usage:
    python3 scripts/macos-runner-watchdog.py RUN_ID ATTEMPT \\
        --stage "rust-build (macos-15)" \\
        --stage "rust-test (macos-15,"
"""
from __future__ import annotations

import argparse
from dataclasses import dataclass
from enum import Enum
import json
import os
import sys
import time
import urllib.error
import urllib.request
from typing import Callable, Mapping, Sequence, TextIO

WATCHDOG_CANCEL_MARKER = "STEVE_MACOS_WATCHDOG_CANCEL"
WATCHDOG_JOB_NAMES = frozenset({"macos-watchdog", "macOS runner watchdog"})
WATCHDOG_QUEUE_TIMEOUT_SECONDS = 8 * 60
WATCHDOG_POLL_INTERVAL_SECONDS = 20
WATCHDOG_MAX_RUNTIME_SECONDS = 75 * 60
WATCHDOG_CANCEL_FLUSH_SECONDS = 3
# Consecutive polls where stage 1 succeeded and every non-watchdog job in the run
# is completed with `success` before assuming no downstream stage will be spawned
# (5 polls = 4 full 20s intervals = 80s matrix expansion grace window).
WATCHDOG_IDLE_EXIT_POLLS = 5
HTTP_CONFLICT_STATUS = 409
NET_TIMEOUT_SECONDS = 30


class WatchdogOutcome(str, Enum):
    ALL_ACQUIRED = "all_acquired"
    UPSTREAM_FAILED = "upstream_failed"
    RUN_COMPLETED = "run_completed"
    TIMED_OUT_CANCELLED = "timed_out_cancelled"
    MAX_RUNTIME_EXCEEDED = "max_runtime_exceeded"


@dataclass(frozen=True)
class WatchdogResult:
    outcome: WatchdogOutcome
    detail: str
    timed_out_job: str | None = None
    waited_seconds: float | None = None


def api(repository: str, token: str, base: str, *, tries: int = 3, sleep=time.sleep, opener=urllib.request.urlopen):
    def call(path: str, method: str = "GET"):
        request = urllib.request.Request(
            f"{base}/repos/{repository}/{path}",
            method=method,
            headers={
                "Accept": "application/vnd.github+json",
                "X-GitHub-Api-Version": "2022-11-28",
                "Authorization": f"Bearer {token}",
            },
        )
        for left in reversed(range(tries)):
            try:
                with opener(request, timeout=NET_TIMEOUT_SECONDS) as answer:
                    body = answer.read()
                return json.loads(body) if body else None
            except urllib.error.HTTPError as error:
                if error.code < 500 or not left:
                    raise
            except OSError:
                if not left:
                    raise
            sleep(2)
        return None

    return call


def jobs_of(call: Callable[..., object], run_id: int, attempt: int) -> list[dict]:
    jobs: list[dict] = []
    page = 1
    while True:
        answer = call(f"actions/runs/{run_id}/attempts/{attempt}/jobs?per_page=100&page={page}")
        if not isinstance(answer, dict):
            return jobs
        batch = answer.get("jobs") or []
        jobs.extend(batch)
        if len(jobs) >= answer.get("total_count", 0) or not batch:
            return jobs
        page += 1


def match_stage_jobs(jobs: Sequence[dict], prefix: str) -> list[dict]:
    return [j for j in jobs if str(j.get("name", "")).startswith(prefix)]


def evaluate_poll(
    jobs: Sequence[dict],
    stages: Sequence[str],
    queued_since: dict[int, float],
    now: float,
    queue_timeout_s: float,
) -> WatchdogResult | None:
    """Inspect one snapshot of attempt jobs; return a terminal WatchdogResult or None to keep polling."""
    watched_jobs: list[dict] = []
    stage_matches: list[list[dict]] = []
    for prefix in stages:
        matched = match_stage_jobs(jobs, prefix)
        stage_matches.append(matched)
        watched_jobs.extend(matched)

    active_queued_ids: set[int] = set()
    for job in watched_jobs:
        job_id = int(job["id"])
        status = job.get("status")
        if status == "queued":
            active_queued_ids.add(job_id)
            started = queued_since.setdefault(job_id, now)
            waited = now - started
            if waited >= queue_timeout_s:
                return WatchdogResult(
                    outcome=WatchdogOutcome.TIMED_OUT_CANCELLED,
                    detail=(
                        f"queued_timeout job={job.get('name')} waited={int(waited)}s "
                        f"limit={int(queue_timeout_s)}s"
                    ),
                    timed_out_job=str(job.get("name", "")),
                    waited_seconds=waited,
                )

    # Clear timers for jobs that left the `queued` state (started or completed).
    for stale_id in list(queued_since):
        if stale_id not in active_queued_ids:
            del queued_since[stale_id]

    # If an earlier stage completed without succeeding, downstream stages will be skipped.
    for prefix, matched in zip(stages[:-1], stage_matches[:-1]):
        if matched and all(j.get("status") == "completed" for j in matched):
            if any(j.get("conclusion") != "success" for j in matched):
                return WatchdogResult(
                    outcome=WatchdogOutcome.UPSTREAM_FAILED,
                    detail=f"earlier stage {prefix!r} completed without success; stopping watchdog",
                )

    # Once every job in the final watched stage has acquired a runner (or completed/skipped), exit cleanly.
    final_jobs = stage_matches[-1]
    if final_jobs and all(j.get("status") in ("in_progress", "completed") for j in final_jobs):
        return WatchdogResult(
            outcome=WatchdogOutcome.ALL_ACQUIRED,
            detail=f"all watched macOS stages acquired a runner (final stage {stages[-1]!r})",
        )

    return None


def non_watchdog_jobs(jobs: Sequence[dict]) -> list[dict]:
    return [j for j in jobs if str(j.get("name", "")) not in WATCHDOG_JOB_NAMES]


def all_non_watchdog_completed(jobs: Sequence[dict]) -> bool:
    other = non_watchdog_jobs(jobs)
    return bool(other) and all(j.get("status") == "completed" for j in other)


def watch(
    call: Callable[..., object],
    run_id: int,
    attempt: int,
    stages: Sequence[str],
    *,
    queue_timeout_s: float = WATCHDOG_QUEUE_TIMEOUT_SECONDS,
    poll_interval_s: float = WATCHDOG_POLL_INTERVAL_SECONDS,
    max_runtime_s: float = WATCHDOG_MAX_RUNTIME_SECONDS,
    cancel_flush_s: float = WATCHDOG_CANCEL_FLUSH_SECONDS,
    monotonic: Callable[[], float] = time.monotonic,
    sleep: Callable[[float], None] = time.sleep,
    out: TextIO = sys.stdout,
) -> WatchdogResult:
    if not stages:
        raise ValueError("at least one --stage prefix is required")

    started_at = monotonic()
    queued_since: dict[int, float] = {}
    idle_after_stage1_polls = 0
    pending_cancel: WatchdogResult | None = None

    while True:
        now = monotonic()
        if now - started_at >= max_runtime_s:
            if pending_cancel is not None:
                print(
                    f"macos-watchdog: reached safety ceiling ({int(max_runtime_s)}s) while retrying cancel",
                    file=out,
                    flush=True,
                )
                return pending_cancel
            result = WatchdogResult(
                outcome=WatchdogOutcome.MAX_RUNTIME_EXCEEDED,
                detail=f"watchdog reached safety ceiling ({int(max_runtime_s)}s); exiting without cancelling",
            )
            print(f"macos-watchdog: {result.detail}", file=out, flush=True)
            return result

        # Retry cancel requests until GitHub accepts the cancellation (or reports 409 / run completed)
        # so a transient 5xx or network blip never strands a self-hosted job queued for 24 hours.
        if pending_cancel is not None:
            try:
                run_info = call(f"actions/runs/{run_id}")
                if isinstance(run_info, dict) and run_info.get("status") == "completed":
                    print("macos-watchdog: run completed before cancel retry; exiting", file=out, flush=True)
                    return pending_cancel
                call(f"actions/runs/{run_id}/cancel", method="POST")
                return pending_cancel
            except urllib.error.HTTPError as exc:
                code = exc.code
                exc.close()
                if code == HTTP_CONFLICT_STATUS:
                    print("macos-watchdog: cancel returned 409 Conflict (already cancelling/completed)", file=out, flush=True)
                    return pending_cancel
                print(
                    f"macos-watchdog: transient cancel API error (HTTP {code}: {exc}); retrying",
                    file=out,
                    flush=True,
                )
                sleep(poll_interval_s)
                continue
            except OSError as exc:
                print(
                    f"macos-watchdog: transient cancel API error ({type(exc).__name__}: {exc}); retrying",
                    file=out,
                    flush=True,
                )
                sleep(poll_interval_s)
                continue

        try:
            run_info = call(f"actions/runs/{run_id}")
            if isinstance(run_info, dict) and run_info.get("status") == "completed":
                result = WatchdogResult(
                    outcome=WatchdogOutcome.RUN_COMPLETED,
                    detail="workflow run already completed",
                )
                print(f"macos-watchdog: {result.detail}", file=out, flush=True)
                return result
            jobs = jobs_of(call, run_id, attempt)
        except (OSError, ValueError, KeyError, urllib.error.HTTPError) as exc:
            # Never cancel a healthy run because of a transient GitHub API hiccup.
            print(f"macos-watchdog: transient API error ({type(exc).__name__}: {exc}); retrying", file=out, flush=True)
            sleep(poll_interval_s)
            continue

        verdict = evaluate_poll(jobs, stages, queued_since, now, queue_timeout_s)
        if verdict is not None:
            if verdict.outcome == WatchdogOutcome.TIMED_OUT_CANCELLED:
                # Emit structured workflow error annotation once before cancelling so
                # `rerun-unacquired.py` can distinguish watchdog fallback from manual cancellation.
                print(f"::error::{WATCHDOG_CANCEL_MARKER}: {verdict.detail}", file=out, flush=True)
                if cancel_flush_s > 0:
                    sleep(cancel_flush_s)
                pending_cancel = verdict
                try:
                    call(f"actions/runs/{run_id}/cancel", method="POST")
                    return pending_cancel
                except urllib.error.HTTPError as exc:
                    code = exc.code
                    exc.close()
                    if code == HTTP_CONFLICT_STATUS:
                        print("macos-watchdog: cancel returned 409 Conflict (already cancelling/completed)", file=out, flush=True)
                        return pending_cancel
                    print(
                        f"macos-watchdog: transient cancel API error (HTTP {code}: {exc}); retrying",
                        file=out,
                        flush=True,
                    )
                    sleep(poll_interval_s)
                    continue
                except OSError as exc:
                    print(
                        f"macos-watchdog: transient cancel API error ({type(exc).__name__}: {exc}); retrying",
                        file=out,
                        flush=True,
                    )
                    sleep(poll_interval_s)
                    continue
            print(f"macos-watchdog: {verdict.detail}", file=out, flush=True)
            return verdict

        stage1 = match_stage_jobs(jobs, stages[0])
        if stage1 and all(j.get("status") == "completed" for j in stage1) and all_non_watchdog_completed(jobs):
            other = non_watchdog_jobs(jobs)
            if any(j.get("conclusion") != "success" for j in other):
                result = WatchdogResult(
                    outcome=WatchdogOutcome.UPSTREAM_FAILED,
                    detail="non-watchdog job completed without success and no downstream macOS stage started",
                )
                print(f"macos-watchdog: {result.detail}", file=out, flush=True)
                return result
            idle_after_stage1_polls += 1
            if idle_after_stage1_polls >= WATCHDOG_IDLE_EXIT_POLLS:
                result = WatchdogResult(
                    outcome=WatchdogOutcome.RUN_COMPLETED,
                    detail="all non-watchdog jobs completed after stage 1 without spawning downstream macOS jobs",
                )
                print(f"macos-watchdog: {result.detail}", file=out, flush=True)
                return result
        else:
            idle_after_stage1_polls = 0

        sleep(poll_interval_s)


def build_parser() -> argparse.ArgumentParser:
    parser = argparse.ArgumentParser(description="Cancel a self-hosted macOS run if jobs stay queued past threshold.")
    parser.add_argument("run", type=int)
    parser.add_argument("attempt", type=int)
    parser.add_argument(
        "--stage",
        action="append",
        required=True,
        help="ordered job name prefix to watch (repeat for sequential stages)",
    )
    parser.add_argument("--queue-timeout", type=float, default=WATCHDOG_QUEUE_TIMEOUT_SECONDS)
    parser.add_argument("--poll-interval", type=float, default=WATCHDOG_POLL_INTERVAL_SECONDS)
    parser.add_argument("--max-runtime", type=float, default=WATCHDOG_MAX_RUNTIME_SECONDS)
    return parser


def main(argv: Sequence[str] | None = None, env: Mapping[str, str] = os.environ, call=None) -> int:
    args = build_parser().parse_args(argv)
    client = call or api(
        env["GITHUB_REPOSITORY"],
        env["GITHUB_TOKEN"],
        env.get("GITHUB_API_URL", "https://api.github.com"),
    )
    result = watch(
        client,
        args.run,
        args.attempt,
        args.stage,
        queue_timeout_s=args.queue_timeout,
        poll_interval_s=args.poll_interval,
        max_runtime_s=args.max_runtime,
    )
    return 1 if result.outcome == WatchdogOutcome.TIMED_OUT_CANCELLED else 0


if __name__ == "__main__":
    raise SystemExit(main())
