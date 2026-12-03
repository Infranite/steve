#!/usr/bin/env python3
"""Rerun a CI or Release push run when it failed or was cancelled only due to runner availability.

    python3 scripts/rerun-unacquired.py RUN_ID ATTEMPT     (in ci-rerun.yml / release-rerun.yml)

Handles four runner-infrastructure failure modes without ever masking real code failures:
1. Hosted runner unacquired: GitHub cancelled waiting jobs with no steps run and the
   annotation "not acquired by Runner". Requests `rerun-failed-jobs` (or a full `rerun`
   if the unacquired runner was `self-hosted`).
2. Self-hosted queue watchdog cancel: `macos-watchdog` cancelled the run after a watched
   self-hosted macOS stage waited past the queue timeout, emitting `STEVE_MACOS_WATCHDOG_CANCEL`.
   Requests a full `rerun` so the next attempt (`attempt > 1`) automatically falls back to
   GitHub-hosted `macos-15`.
3. Mid-run runner loss: a runner lost communication or received a shutdown signal mid-job
   with no earlier failed step (ignoring trailing successful teardown steps such as
   `Complete job`, `Post ...`, and the `if: always()` cache-prune step). Requests a full
   `rerun` so the next attempt falls back to GitHub-hosted `macos-15`.
4. Self-hosted local archive missing: a `rust-test (macos-15, ...)` job failed its dedicated
   structured gate step `Require self-hosted local Rust test archive` (`conclusion == "failure"`)
   with no prior failed step. Requests a full `rerun` so the next attempt falls back to
   `macos-15`.

A job that ran and failed a real build, test, or check step is never rerun, nor is a manual
user cancellation. Each run is rerun at most MAX_RERUNS times, and only when no newer push
run exists on the same workflow and branch/tag. Exit code is 0 either way.
"""
from __future__ import annotations

import argparse
from dataclasses import dataclass
from enum import Enum
import json
import os
import re
import sys
import time
import urllib.error
import urllib.request
from typing import Callable, Sequence

MAX_RERUNS = 3
UNACQUIRED = "not acquired by Runner"
SELF_HOSTED_UNACQUIRED_HINT = "self-hosted"
WATCHDOG_CANCEL_MARKER = "STEVE_MACOS_WATCHDOG_CANCEL"
REQUIRE_LOCAL_ARCHIVE_STEP_NAME = "Require self-hosted local Rust test archive"
SELF_HOSTED_LOCAL_ARCHIVE_PLATFORM = "macos-15"
WATCHDOG_JOB_NAMES = frozenset({"macos-watchdog", "macOS runner watchdog"})
RUNNER_LOST_MARKERS: tuple[str, ...] = (
    "lost communication with the server",
    "received a shutdown signal",
    "runner has shut down",
    "unexpectedly shut down",
)
# Trailing teardown steps that GitHub Actions (or our `if: always()` disk-cap post-step)
# may record as `success` after an interrupted work step. Stripped from the tail ONLY when
# their own conclusion is `success`.
COMPLETE_JOB_STEP_NAME = "Complete job"
POST_STEP_PREFIX = "Post "
PRUNE_STEP_NAME = "Prune ephemeral artifacts and enforce self-hosted disk cap"
GATE = "CI gate"
NET_TIMEOUT = 30
FAILED = frozenset({"failure", "cancelled", "timed_out", "startup_failure"})
HARD_FAILURE = frozenset({"failure", "timed_out", "startup_failure"})
EXECUTED_STEP_CONCLUSIONS = frozenset({"success", "failure", "cancelled"})


class RerunMode(str, Enum):
    FAILED_JOBS = "rerun-failed-jobs"
    FULL_RUN = "rerun"


@dataclass(frozen=True)
class RerunDecision:
    why: str | None
    refusal: str | None
    mode: RerunMode | None = None


def platform(name: str, job: str) -> str | None:
    """The runner in a `rust-build (RUNNER)`, `rust-test (RUNNER, k/N)` or `rust (RUNNER)` job name, or None."""
    m = re.fullmatch(rf"{job} \(([^,)]+)(?:, [^)]*)?\)", name)
    return m and m.group(1)


def is_teardown_step(step: dict) -> bool:
    name = str(step.get("name") or "")
    return (
        name == COMPLETE_JOB_STEP_NAME
        or name.startswith(POST_STEP_PREFIX)
        or name == PRUNE_STEP_NAME
    )


def has_any_failed_step(job: dict) -> bool:
    return any(step.get("conclusion") == "failure" for step in (job.get("steps") or []))


def has_failed_step_named(job: dict, step_name: str) -> bool:
    return any(
        step.get("name") == step_name and step.get("conclusion") == "failure"
        for step in (job.get("steps") or [])
    )


def is_missing_local_archive_job(job: dict) -> bool:
    return (
        platform(str(job.get("name") or ""), "rust-test") == SELF_HOSTED_LOCAL_ARCHIVE_PLATFORM
        and has_failed_step_named(job, REQUIRE_LOCAL_ARCHIVE_STEP_NAME)
        and not has_prior_failed_step(job)
    )


def has_prior_failed_step(job: dict) -> bool:
    """True when an earlier work step failed and a later step also executed (real failure before runner died)."""
    steps = sorted(job.get("steps") or [], key=lambda s: s.get("number", 0))
    executed = [
        s for s in steps
        if s.get("conclusion") in EXECUTED_STEP_CONCLUSIONS or s.get("status") == "in_progress"
    ]
    # Strip trailing successful teardown steps (`Complete job`, `Post ...`, `if: always()` cache prune).
    # If a teardown step ended `cancelled` or `failure`, stop stripping so a real failure followed by
    # a runner crash during teardown is still detected as a prior failed step.
    while executed and executed[-1].get("conclusion") == "success" and is_teardown_step(executed[-1]):
        executed.pop()
    return any(s.get("conclusion") == "failure" for s in executed[:-1])


def has_runner_lost_annotation(messages: Sequence[str]) -> bool:
    lowered = [m.lower() for m in messages]
    return any(marker in msg for msg in lowered for marker in RUNNER_LOST_MARKERS)


def decide(jobs: Sequence[dict], annotations: Callable[[dict], Sequence[str]], attempt: int) -> RerunDecision:
    """Return a RerunDecision stating why/how the run may be rerun, or why it must not."""
    if attempt > MAX_RERUNS:
        return RerunDecision(None, f"attempt {attempt}: already rerun {MAX_RERUNS} times")

    failed = [j for j in jobs if j.get("conclusion") in FAILED]
    if not failed:
        return RerunDecision(None, "no failed job")

    notes_cache: dict[int, list[str]] = {}

    def notes_of(job: dict) -> list[str]:
        job_id = int(job["id"])
        if job_id not in notes_cache:
            notes_cache[job_id] = list(annotations(job))
        return notes_cache[job_id]

    # Path 2: macOS queue watchdog cancelled the run after self-hosted stayed queued too long.
    watchdog_cancelled = [
        j for j in jobs
        if j.get("name") in WATCHDOG_JOB_NAMES and any(WATCHDOG_CANCEL_MARKER in m for m in notes_of(j))
    ]
    if watchdog_cancelled:
        for j in failed:
            if j in watchdog_cancelled or j.get("name") == GATE:
                continue
            if j.get("conclusion") in HARD_FAILURE:
                return RerunDecision(None, f"{j['name']} ended {j.get('conclusion')} before watchdog cancel")
            if has_any_failed_step(j):
                return RerunDecision(None, f"{j['name']} had a failed step before watchdog cancel")
        names = ", ".join(j["name"] for j in watchdog_cancelled)
        return RerunDecision(
            why=f"macOS runner watchdog cancelled stalled queue ({names})",
            refusal=None,
            mode=RerunMode.FULL_RUN,
        )

    # Path 1 (unacquired), Path 4 (self-hosted local archive missing via structured step),
    # and Path 3 (runner lost mid-run).
    unacquired = [
        j for j in failed
        if not j.get("steps") and any(UNACQUIRED in m for m in notes_of(j))
    ]
    unacquired_ids = {j["id"] for j in unacquired}
    local_archive_missing = [
        j for j in failed
        if j["id"] not in unacquired_ids
        and is_missing_local_archive_job(j)
    ]
    local_archive_missing_ids = {j["id"] for j in local_archive_missing}
    runner_lost = [
        j for j in failed
        if j["id"] not in unacquired_ids
        and j["id"] not in local_archive_missing_ids
        and has_runner_lost_annotation(notes_of(j))
        and not has_prior_failed_step(j)
    ]
    runner_lost_ids = {j["id"] for j in runner_lost}

    infra_jobs = unacquired + runner_lost + local_archive_missing
    if not infra_jobs:
        return RerunDecision(None, "no job failed for want of a runner")

    starved = (
        {platform(j["name"], "rust-build") for j in infra_jobs}
        | {platform(j["name"], "rust-test") for j in infra_jobs}
    ) - {None}

    for j in failed:
        jid = j["id"]
        if jid in unacquired_ids or jid in runner_lost_ids or jid in local_archive_missing_ids:
            continue
        if j["name"] == GATE or platform(j["name"], "rust") in starved:
            continue
        if j["name"] in WATCHDOG_JOB_NAMES and j.get("conclusion") == "cancelled":
            continue
        return RerunDecision(None, f"{j['name']} ran and ended {j.get('conclusion')}")

    self_hosted_unacquired = any(
        SELF_HOSTED_UNACQUIRED_HINT in m.lower()
        for j in unacquired
        for m in notes_of(j)
    )
    if runner_lost:
        names = ", ".join(j["name"] for j in infra_jobs)
        return RerunDecision(
            why=f"runner lost communication or shut down mid-run ({names})",
            refusal=None,
            mode=RerunMode.FULL_RUN,
        )
    if local_archive_missing:
        names = ", ".join(j["name"] for j in infra_jobs)
        return RerunDecision(
            why=f"self-hosted local test archive missing ({names})",
            refusal=None,
            mode=RerunMode.FULL_RUN,
        )
    if self_hosted_unacquired:
        names = ", ".join(j["name"] for j in unacquired)
        return RerunDecision(
            why=f"self-hosted runner did not acquire jobs ({names})",
            refusal=None,
            mode=RerunMode.FULL_RUN,
        )
    names = ", ".join(j["name"] for j in unacquired)
    return RerunDecision(
        why=f"only unacquired jobs failed ({names})",
        refusal=None,
        mode=RerunMode.FAILED_JOBS,
    )


def newer_run(call, run):
    """A push run on the same workflow and branch/tag started after `run`, if any (any status)."""
    this = call(f"actions/runs/{run}")
    branch = this.get("head_branch") or "main"
    if branch == "main":
        found = call(f"actions/workflows/{this['workflow_id']}/runs?branch=main&event=push&per_page=20")
        runs = found.get("workflow_runs") or []
    else:
        # GitHub's `?branch=` query matches branches only and returns an empty list for tag pushes.
        # Fetch recent push runs of this workflow and filter client-side by `head_branch`.
        found = call(f"actions/workflows/{this['workflow_id']}/runs?event=push&per_page=20")
        runs = [r for r in (found.get("workflow_runs") or []) if r.get("head_branch") == branch]
    return next((r for r in runs if (r.get("run_number") or 0) > this["run_number"]), None)


def api(repository, token, base, *, tries=3, sleep=time.sleep, opener=urllib.request.urlopen):
    def call(path, method="GET"):
        request = urllib.request.Request(f"{base}/repos/{repository}/{path}", method=method, headers={
            "Accept": "application/vnd.github+json", "X-GitHub-Api-Version": "2022-11-28",
            "Authorization": f"Bearer {token}"})
        for left in reversed(range(tries)):
            try:
                with opener(request, timeout=NET_TIMEOUT) as answer:
                    body = answer.read()
                return json.loads(body) if body else None
            except urllib.error.HTTPError as error:  # GitHub answers 5xx now and then; a 4xx will not change
                if error.code < 500 or not left:
                    raise
            except OSError:
                if not left:
                    raise
            sleep(2)
    return call


def jobs_of(call, run, attempt):
    jobs, page = [], 1
    while True:
        answer = call(f"actions/runs/{run}/attempts/{attempt}/jobs?per_page=100&page={page}")
        jobs += answer.get("jobs") or []
        if len(jobs) >= answer.get("total_count", 0) or not answer.get("jobs"):
            return jobs
        page += 1


def main(argv=None, env=os.environ, call=None):
    ap = argparse.ArgumentParser(description=__doc__.split("\n\n")[0])
    ap.add_argument("run", type=int)
    ap.add_argument("attempt", type=int)
    args = ap.parse_args(argv)
    call = call or api(env["GITHUB_REPOSITORY"], env["GITHUB_TOKEN"],
                       env.get("GITHUB_API_URL", "https://api.github.com"))
    try:
        jobs = jobs_of(call, args.run, args.attempt)
        if newer := newer_run(call, args.run):
            print(f"Not rerun: a newer push run exists ({newer.get('html_url', newer.get('id'))})")
            return 0
        decision = decide(
            jobs,
            lambda j: [a.get("message", "") for a in call(f"check-runs/{j['id']}/annotations") or []],
            args.attempt,
        )
    except (OSError, ValueError, KeyError) as error:
        decision = RerunDecision(None, f"could not tell ({type(error).__name__}: {error})")
    if decision.why is None or decision.mode is None:
        print(f"Not rerun: {decision.refusal}")
        return 0
    call(f"actions/runs/{args.run}/{decision.mode.value}", method="POST")
    if decision.mode == RerunMode.FULL_RUN:
        print(f"Full run rerun requested (hosted fallback): {decision.why}")
    else:
        print(f"Rerun of the failed jobs requested: {decision.why}")
    return 0


if __name__ == "__main__":
    sys.exit(main())
