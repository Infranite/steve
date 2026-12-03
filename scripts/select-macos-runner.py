#!/usr/bin/env python3
"""Select the macOS CI/Release runner (optional self-hosted arm64 vs GitHub-hosted macos-15).

Self-hosted macOS runners are strictly restricted to trusted `push` events on an
allowed ref (`refs/heads/main` for CI, `refs/tags/v*` for Release) and require a
fresh online status signal in repository variable `MACOS_RUNNER_STATUS`. Any
untrusted event (`pull_request`, `merge_group`), kill switch
(`MACOS_RUNNER_DISABLED=1`), rerun attempt (`attempt > 1`), missing/malformed/
stale status, or offline runner fails closed to GitHub-hosted `macos-15`.

Usage:
    python3 scripts/select-macos-runner.py --mode ci --allowed-ref refs/heads/main
    python3 scripts/select-macos-runner.py --mode release --allowed-ref-prefix refs/tags/v
"""
from __future__ import annotations

import argparse
from dataclasses import dataclass
from datetime import datetime, timezone
from enum import Enum
import json
import math
import os
from pathlib import Path
import sys
import time
from typing import Callable, Mapping, Sequence
import urllib.error
import urllib.request

HOSTED_MACOS_RUNNER = "macos-15"
HOSTED_LINUX_RUNNER = "ubuntu-22.04"
# Generic default labels so any standard self-hosted macOS ARM64 runner matches out of the box;
# operators who want to pin a specific machine label configure repository variable `MACOS_RUNNER_LABELS`.
DEFAULT_SELF_HOSTED_LABELS: tuple[str, ...] = ("self-hosted", "macOS", "ARM64")

# Freshness window for `MACOS_RUNNER_STATUS.checked_at` relative to `reference_time` (the workflow
# run's `created_at`, when GitHub resolved `vars.MACOS_RUNNER_STATUS`). A heartbeat written every
# minute allows up to 5 missed probes before falling back to GitHub-hosted macOS.
STATUS_MAX_AGE_SECONDS = 300
# Absolute freshness ceiling against current wall-clock time (`now`). Even if the status was fresh
# when the run was created, a run queued past 30 minutes relies on an overly old snapshot and
# falls back to GitHub-hosted macOS directly (while shorter waits remain protected by the watchdog).
STATUS_ABSOLUTE_MAX_AGE_SECONDS = 30 * 60
# Reject timestamps far in the future (corrupt clock or millisecond epoch passed as seconds).
STATUS_MAX_FUTURE_SKEW_SECONDS = 60

# Bounded GitHub API lookup for the workflow run's `created_at` timestamp.
RUN_API_TIMEOUT_SECONDS = 10
RUN_API_TRIES = 2
RUN_API_RETRY_DELAY_SECONDS = 1
DEFAULT_GITHUB_API_URL = "https://api.github.com"

SELF_HOSTED_MACOS_SHARDS = 1
DEFAULT_HOSTED_MACOS_SHARDS = 2
DEFAULT_HOSTED_LINUX_SHARDS = 4

DISABLED_VALUES = frozenset({"1", "true", "yes", "on"})

LINUX_RELEASE_TARGET = "x86_64-unknown-linux-gnu"
MACOS_RELEASE_TARGET = "aarch64-apple-darwin"


class SelectionReason(str, Enum):
    SELF_HOSTED_ONLINE = "self_hosted_online"
    UNTRUSTED_EVENT = "untrusted_event"
    UNTRUSTED_REF = "untrusted_ref"
    RERUN_FALLBACK_TO_HOSTED = "rerun_fallback_to_hosted"
    DISABLED_BY_VAR = "disabled_by_var"
    INVALID_LABELS = "invalid_labels"
    STATUS_MISSING = "status_missing"
    STATUS_INVALID = "status_invalid"
    RUNNER_OFFLINE = "runner_offline"
    STATUS_STALE = "status_stale"
    STATUS_FUTURE_SKEW = "status_future_skew"


@dataclass(frozen=True)
class RunnerDecision:
    runs_on: str | tuple[str, ...]
    self_hosted: bool
    reason: SelectionReason
    detail: str
    busy: bool | None = None
    age_seconds: float | None = None
    wall_age_seconds: float | None = None

    @property
    def runner_mode(self) -> str:
        return "self-hosted" if self.self_hosted else "hosted"

    def runs_on_json(self) -> str:
        value: object = list(self.runs_on) if isinstance(self.runs_on, tuple) else self.runs_on
        return json.dumps(value, separators=(",", ":"))


def _hosted(
    reason: SelectionReason,
    detail: str,
    *,
    busy: bool | None = None,
    age_seconds: float | None = None,
    wall_age_seconds: float | None = None,
) -> RunnerDecision:
    return RunnerDecision(
        runs_on=HOSTED_MACOS_RUNNER,
        self_hosted=False,
        reason=reason,
        detail=detail,
        busy=busy,
        age_seconds=age_seconds,
        wall_age_seconds=wall_age_seconds,
    )


def parse_self_hosted_labels(raw: str | None) -> tuple[str, ...] | None:
    """Parse optional `MACOS_RUNNER_LABELS` (JSON string array or CSV), defaulting to DEFAULT_SELF_HOSTED_LABELS."""
    if raw is None or not raw.strip():
        return DEFAULT_SELF_HOSTED_LABELS
    text = raw.strip()
    if text.startswith("["):
        try:
            parsed = json.loads(text)
        except json.JSONDecodeError:
            return None
        if not isinstance(parsed, list) or not parsed or not all(isinstance(x, str) and x.strip() for x in parsed):
            return None
        labels = tuple(x.strip() for x in parsed)
    else:
        labels = tuple(part.strip() for part in text.split(",") if part.strip())
        if not labels:
            return None
    if "self-hosted" not in labels:
        return None
    return labels


def is_disabled(raw: str | None) -> bool:
    return (raw or "").strip().lower() in DISABLED_VALUES


def parse_timestamp(raw: str | int | float | None) -> float | None:
    """Parse a finite Unix epoch timestamp (seconds) or timezone-aware ISO-8601 timestamp."""
    if raw is None or type(raw) is bool:
        return None
    if type(raw) in (int, float):
        val = float(raw)
        return val if math.isfinite(val) else None
    text = str(raw).strip()
    if not text:
        return None
    try:
        val = float(text)
    except ValueError:
        pass
    else:
        return val if math.isfinite(val) else None
    iso_text = f"{text[:-1]}+00:00" if text.endswith(("Z", "z")) else text
    try:
        dt = datetime.fromisoformat(iso_text)
    except ValueError:
        return None
    if dt.tzinfo is None:
        return None
    return dt.astimezone(timezone.utc).timestamp()


def fetch_run_created_at(
    repository: str,
    run_id: str,
    token: str | None,
    *,
    api_url: str = DEFAULT_GITHUB_API_URL,
    tries: int = RUN_API_TRIES,
    timeout: float = RUN_API_TIMEOUT_SECONDS,
    sleep: Callable[[float], None] = time.sleep,
    opener: Callable[..., object] = urllib.request.urlopen,
) -> float | None:
    """Fetch the current workflow run's `created_at` timestamp from the GitHub Actions API.

    GitHub resolves repository `vars.*` when the workflow run is created, so `created_at` is the
    exact snapshot timestamp for `MACOS_RUNNER_STATUS`. Fails softly to `None` (caller falls back to
    wall-clock `now`, preserving fail-closed behaviour on API errors).
    """
    repo = repository.strip()
    rid = run_id.strip()
    if "/" not in repo or not rid.isdigit():
        return None
    headers = {
        "Accept": "application/vnd.github+json",
        "X-GitHub-Api-Version": "2022-11-28",
    }
    if token and token.strip():
        headers["Authorization"] = f"Bearer {token.strip()}"
    url = f"{api_url.rstrip('/')}/repos/{repo}/actions/runs/{rid}"
    request = urllib.request.Request(url, method="GET", headers=headers)
    for left in reversed(range(max(1, tries))):
        try:
            with opener(request, timeout=timeout) as answer:  # type: ignore[operator]
                body = answer.read()
            payload = json.loads(body) if body else None
            if isinstance(payload, dict):
                return parse_timestamp(payload.get("created_at"))
            return None
        except urllib.error.HTTPError as err:
            code = err.code
            err.close()
            if code < 500 or not left:
                print(
                    f"warning: failed to fetch workflow run created_at (HTTP {code}); "
                    "falling back to job wall clock",
                    file=sys.stderr,
                )
                return None
        except (OSError, json.JSONDecodeError) as err:
            if not left:
                print(
                    f"warning: failed to fetch workflow run created_at ({err}); "
                    "falling back to job wall clock",
                    file=sys.stderr,
                )
                return None
        sleep(RUN_API_RETRY_DELAY_SECONDS)
    return None


def _ref_allowed(ref: str, allowed_ref: str | None, allowed_ref_prefix: str | None) -> bool:
    if allowed_ref is not None and ref == allowed_ref:
        return True
    if allowed_ref_prefix is not None and ref.startswith(allowed_ref_prefix):
        return True
    return False


def _needs_run_created_at(
    *,
    event_name: str,
    ref: str,
    allowed_ref: str | None,
    allowed_ref_prefix: str | None,
    status_raw: str | None,
    disabled_raw: str | None,
    labels_raw: str | None,
    attempt: int,
) -> bool:
    """Return True only when this invocation will actually evaluate `MACOS_RUNNER_STATUS` freshness."""
    return (
        event_name == "push"
        and _ref_allowed(ref, allowed_ref, allowed_ref_prefix)
        and attempt <= 1
        and not is_disabled(disabled_raw)
        and parse_self_hosted_labels(labels_raw) is not None
        and status_raw is not None
        and bool(status_raw.strip())
    )


def select_macos_runner(
    *,
    event_name: str,
    ref: str,
    allowed_ref: str | None = None,
    allowed_ref_prefix: str | None = None,
    status_raw: str | None = None,
    disabled_raw: str | None = None,
    labels_raw: str | None = None,
    attempt: int = 1,
    reference_time: float | None = None,
    now: float | None = None,
) -> RunnerDecision:
    """Decide whether this workflow attempt may use the self-hosted macOS runner."""
    # 1. Security boundary: never dispatch untrusted PR or merge_group events to self-hosted.
    if event_name != "push":
        return _hosted(
            SelectionReason.UNTRUSTED_EVENT,
            f"event {event_name!r} is not a trusted push",
        )
    if not _ref_allowed(ref, allowed_ref, allowed_ref_prefix):
        return _hosted(
            SelectionReason.UNTRUSTED_REF,
            f"ref {ref!r} is outside allowed self-hosted push refs",
        )

    # 2. Automatic fallback on rerun attempts: guarantees a watchdog cancel or mid-run
    #    runner disconnect lands on GitHub-hosted macos-15 even before the status probe refreshes.
    if attempt > 1:
        return _hosted(
            SelectionReason.RERUN_FALLBACK_TO_HOSTED,
            f"run attempt {attempt} > 1 falls back to {HOSTED_MACOS_RUNNER}",
        )

    # 3. Operator kill switch.
    if is_disabled(disabled_raw):
        return _hosted(
            SelectionReason.DISABLED_BY_VAR,
            "MACOS_RUNNER_DISABLED is set",
        )

    labels = parse_self_hosted_labels(labels_raw)
    if labels is None:
        return _hosted(
            SelectionReason.INVALID_LABELS,
            "MACOS_RUNNER_LABELS is malformed or missing 'self-hosted'",
        )

    # 4. Availability signal from `MACOS_RUNNER_STATUS`.
    if status_raw is None or not status_raw.strip():
        return _hosted(
            SelectionReason.STATUS_MISSING,
            "MACOS_RUNNER_STATUS is unset or empty",
        )
    try:
        payload = json.loads(status_raw)
    except json.JSONDecodeError as exc:
        return _hosted(
            SelectionReason.STATUS_INVALID,
            f"MACOS_RUNNER_STATUS is invalid JSON: {exc.msg}",
        )
    if not isinstance(payload, dict):
        return _hosted(
            SelectionReason.STATUS_INVALID,
            "MACOS_RUNNER_STATUS must be a JSON object",
        )

    online = payload.get("online")
    if type(online) is not bool:
        return _hosted(
            SelectionReason.STATUS_INVALID,
            "MACOS_RUNNER_STATUS.online must be a boolean",
        )

    busy_val = payload.get("busy")
    if busy_val is not None and type(busy_val) is not bool:
        return _hosted(
            SelectionReason.STATUS_INVALID,
            "MACOS_RUNNER_STATUS.busy must be a boolean when present",
        )

    checked_at = payload.get("checked_at")
    if type(checked_at) not in (int, float) or not math.isfinite(float(checked_at)):
        return _hosted(
            SelectionReason.STATUS_INVALID,
            "MACOS_RUNNER_STATUS.checked_at must be a finite Unix timestamp in seconds",
        )

    now_s = time.time() if now is None else float(now)
    ref_s = now_s if reference_time is None else float(reference_time)
    ref_age_s = ref_s - float(checked_at)
    wall_age_s = now_s - float(checked_at)

    if not online:
        return _hosted(
            SelectionReason.RUNNER_OFFLINE,
            f"self-hosted macOS runner reported offline (age={ref_age_s:.0f}s)",
            busy=busy_val,
            age_seconds=ref_age_s,
            wall_age_seconds=wall_age_s,
        )
    if ref_age_s < -STATUS_MAX_FUTURE_SKEW_SECONDS:
        skew_detail = (
            f"MACOS_RUNNER_STATUS.checked_at is {-ref_age_s:.0f}s ahead of run creation"
            if reference_time is not None
            else f"MACOS_RUNNER_STATUS.checked_at is {-ref_age_s:.0f}s in the future"
        )
        return _hosted(
            SelectionReason.STATUS_FUTURE_SKEW,
            skew_detail,
            busy=busy_val,
            age_seconds=ref_age_s,
            wall_age_seconds=wall_age_s,
        )
    if wall_age_s < -STATUS_MAX_FUTURE_SKEW_SECONDS:
        return _hosted(
            SelectionReason.STATUS_FUTURE_SKEW,
            f"MACOS_RUNNER_STATUS.checked_at is {-wall_age_s:.0f}s in the future",
            busy=busy_val,
            age_seconds=ref_age_s,
            wall_age_seconds=wall_age_s,
        )
    if ref_age_s > STATUS_MAX_AGE_SECONDS:
        stale_detail = (
            f"MACOS_RUNNER_STATUS was stale at run creation "
            f"(age={ref_age_s:.0f}s > {STATUS_MAX_AGE_SECONDS}s, wall_age={wall_age_s:.0f}s)"
            if reference_time is not None
            else f"MACOS_RUNNER_STATUS is stale (age={ref_age_s:.0f}s > {STATUS_MAX_AGE_SECONDS}s)"
        )
        return _hosted(
            SelectionReason.STATUS_STALE,
            stale_detail,
            busy=busy_val,
            age_seconds=ref_age_s,
            wall_age_seconds=wall_age_s,
        )
    if reference_time is not None and wall_age_s > STATUS_ABSOLUTE_MAX_AGE_SECONDS:
        return _hosted(
            SelectionReason.STATUS_STALE,
            f"MACOS_RUNNER_STATUS exceeded absolute age cap "
            f"(wall_age={wall_age_s:.0f}s > {STATUS_ABSOLUTE_MAX_AGE_SECONDS}s, run_create_age={ref_age_s:.0f}s)",
            busy=busy_val,
            age_seconds=ref_age_s,
            wall_age_seconds=wall_age_s,
        )

    busy_note = f", busy={busy_val}" if busy_val is not None else ""
    if reference_time is not None:
        queue_wait_s = max(0.0, now_s - ref_s)
        detail = (
            f"selected self-hosted macOS runner {list(labels)} "
            f"(age={ref_age_s:.0f}s at run creation, wall_age={wall_age_s:.0f}s, "
            f"queue_wait={queue_wait_s:.0f}s{busy_note})"
        )
    else:
        detail = f"selected self-hosted macOS runner {list(labels)} (age={ref_age_s:.0f}s{busy_note})"
    return RunnerDecision(
        runs_on=labels,
        self_hosted=True,
        reason=SelectionReason.SELF_HOSTED_ONLINE,
        detail=detail,
        busy=busy_val,
        age_seconds=ref_age_s,
        wall_age_seconds=wall_age_s,
    )


def shard_matrix(count: int) -> list[dict[str, int]]:
    return [{"shard": k, "shards": count} for k in range(1, count + 1)]


def parse_hosted_shards(raw: str | None) -> tuple[int, int]:
    """Return `(linux_shards, macos_hosted_shards)` from `RUST_TEST_SHARDS` env JSON."""
    if not raw or not raw.strip():
        return DEFAULT_HOSTED_LINUX_SHARDS, DEFAULT_HOSTED_MACOS_SHARDS
    data = json.loads(raw)
    if not isinstance(data, dict):
        raise ValueError("RUST_TEST_SHARDS must be a JSON object")
    linux = int(data[HOSTED_LINUX_RUNNER])
    macos = int(data[HOSTED_MACOS_RUNNER])
    if linux < 1 or macos < 1:
        raise ValueError("shard counts must be >= 1")
    return linux, macos


def build_outputs(
    decision: RunnerDecision,
    *,
    mode: str,
    rust_test_shards_raw: str | None = None,
) -> dict[str, str]:
    outputs: dict[str, str] = {
        "macos_runs_on": decision.runs_on_json(),
        "macos_self_hosted": "true" if decision.self_hosted else "false",
        "macos_runner_mode": decision.runner_mode,
        "macos_reason": decision.reason.value,
    }
    if mode == "ci":
        linux_n, macos_hosted_n = parse_hosted_shards(rust_test_shards_raw)
        macos_n = SELF_HOSTED_MACOS_SHARDS if decision.self_hosted else macos_hosted_n
        outputs["linux_shards"] = json.dumps(shard_matrix(linux_n), separators=(",", ":"))
        outputs["macos_shards"] = json.dumps(shard_matrix(macos_n), separators=(",", ":"))
        outputs["macos_shard_count"] = str(macos_n)
    elif mode == "release":
        macos_runner: object = list(decision.runs_on) if isinstance(decision.runs_on, tuple) else decision.runs_on
        matrix = [
            {
                "runner": HOSTED_LINUX_RUNNER,
                "target": LINUX_RELEASE_TARGET,
                "self_hosted": False,
            },
            {
                "runner": macos_runner,
                "target": MACOS_RELEASE_TARGET,
                "self_hosted": decision.self_hosted,
            },
        ]
        outputs["release_matrix"] = json.dumps(matrix, separators=(",", ":"))
    else:
        raise ValueError(f"unknown mode: {mode!r}")
    return outputs


def _parse_attempt(raw: str | None) -> int:
    if raw is None or not raw.strip():
        return 1
    try:
        val = int(raw.strip())
    except ValueError:
        return 1
    return max(1, val)


def build_parser() -> argparse.ArgumentParser:
    parser = argparse.ArgumentParser(description="Select macOS CI/Release runner with automatic hosted fallback.")
    parser.add_argument("--mode", choices=("ci", "release"), required=True)
    parser.add_argument("--allowed-ref", default=None, help="exact trusted ref (e.g. refs/heads/main)")
    parser.add_argument("--allowed-ref-prefix", default=None, help="trusted ref prefix (e.g. refs/tags/v)")
    parser.add_argument(
        "--reference-time",
        default=None,
        help="override freshness reference timestamp (ISO-8601 UTC or Unix epoch seconds; defaults to run created_at)",
    )
    parser.add_argument("--now", type=float, default=None, help="override current Unix timestamp (seconds, for tests)")
    parser.add_argument("--github-output", type=Path, default=None, help="path to GITHUB_OUTPUT file")
    return parser


def main(
    argv: Sequence[str] | None = None,
    env: Mapping[str, str] = os.environ,
    *,
    opener: Callable[..., object] = urllib.request.urlopen,
    sleep: Callable[[float], None] = time.sleep,
) -> int:
    args = build_parser().parse_args(argv)
    if args.allowed_ref is None and args.allowed_ref_prefix is None:
        print("error: supply --allowed-ref or --allowed-ref-prefix", file=sys.stderr)
        return 2

    event_name = env.get("GITHUB_EVENT_NAME", "")
    ref = env.get("GITHUB_REF", "")
    status_raw = env.get("MACOS_RUNNER_STATUS")
    disabled_raw = env.get("MACOS_RUNNER_DISABLED")
    labels_raw = env.get("MACOS_RUNNER_LABELS")
    attempt = _parse_attempt(env.get("GITHUB_RUN_ATTEMPT"))

    reference_time: float | None = None
    explicit_ref = args.reference_time if args.reference_time is not None else env.get("MACOS_RUNNER_STATUS_REFERENCE_TIME")
    if explicit_ref is not None and str(explicit_ref).strip():
        reference_time = parse_timestamp(explicit_ref)
        if reference_time is None:
            print(
                f"warning: ignoring unparseable reference time {explicit_ref!r}; falling back to job wall clock",
                file=sys.stderr,
            )
    elif (
        _needs_run_created_at(
            event_name=event_name,
            ref=ref,
            allowed_ref=args.allowed_ref,
            allowed_ref_prefix=args.allowed_ref_prefix,
            status_raw=status_raw,
            disabled_raw=disabled_raw,
            labels_raw=labels_raw,
            attempt=attempt,
        )
        and env.get("GITHUB_REPOSITORY")
        and env.get("GITHUB_RUN_ID")
    ):
        reference_time = fetch_run_created_at(
            env["GITHUB_REPOSITORY"],
            env["GITHUB_RUN_ID"],
            env.get("GITHUB_TOKEN"),
            api_url=env.get("GITHUB_API_URL", DEFAULT_GITHUB_API_URL),
            opener=opener,
            sleep=sleep,
        )

    decision = select_macos_runner(
        event_name=event_name,
        ref=ref,
        allowed_ref=args.allowed_ref,
        allowed_ref_prefix=args.allowed_ref_prefix,
        status_raw=status_raw,
        disabled_raw=disabled_raw,
        labels_raw=labels_raw,
        attempt=attempt,
        reference_time=reference_time,
        now=args.now,
    )
    outputs = build_outputs(
        decision,
        mode=args.mode,
        rust_test_shards_raw=env.get("RUST_TEST_SHARDS"),
    )

    out_path = args.github_output or (Path(env["GITHUB_OUTPUT"]) if env.get("GITHUB_OUTPUT") else None)
    if out_path is not None:
        with out_path.open("a", encoding="utf-8") as fh:
            for key, value in outputs.items():
                fh.write(f"{key}={value}\n")

    print(
        f"macOS runner selection ({args.mode}): mode={decision.runner_mode} "
        f"runs_on={decision.runs_on_json()} reason={decision.reason.value} ({decision.detail})"
    )
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
