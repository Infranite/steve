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
from enum import Enum
import json
import math
import os
from pathlib import Path
import sys
import time
from typing import Mapping, Sequence

HOSTED_MACOS_RUNNER = "macos-15"
HOSTED_LINUX_RUNNER = "ubuntu-22.04"
# Generic default labels so any standard self-hosted macOS ARM64 runner matches out of the box;
# operators who want to pin a specific machine label configure repository variable `MACOS_RUNNER_LABELS`.
DEFAULT_SELF_HOSTED_LABELS: tuple[str, ...] = ("self-hosted", "macOS", "ARM64")

# Freshness window for `MACOS_RUNNER_STATUS.checked_at` (seconds). A heartbeat written
# every minute allows up to 5 missed probes before falling back to GitHub-hosted macOS.
STATUS_MAX_AGE_SECONDS = 300
# Reject timestamps far in the future (corrupt clock or millisecond epoch passed as seconds).
STATUS_MAX_FUTURE_SKEW_SECONDS = 60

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
) -> RunnerDecision:
    return RunnerDecision(
        runs_on=HOSTED_MACOS_RUNNER,
        self_hosted=False,
        reason=reason,
        detail=detail,
        busy=busy,
        age_seconds=age_seconds,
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
    now: float | None = None,
) -> RunnerDecision:
    """Decide whether this workflow attempt may use the self-hosted macOS runner."""
    # 1. Security boundary: never dispatch untrusted PR or merge_group events to self-hosted.
    if event_name != "push":
        return _hosted(
            SelectionReason.UNTRUSTED_EVENT,
            f"event {event_name!r} is not a trusted push",
        )
    ref_ok = False
    if allowed_ref is not None and ref == allowed_ref:
        ref_ok = True
    if allowed_ref_prefix is not None and ref.startswith(allowed_ref_prefix):
        ref_ok = True
    if not ref_ok:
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
    age_s = now_s - float(checked_at)

    if not online:
        return _hosted(
            SelectionReason.RUNNER_OFFLINE,
            f"self-hosted macOS runner reported offline (age={age_s:.0f}s)",
            busy=busy_val,
            age_seconds=age_s,
        )
    if age_s > STATUS_MAX_AGE_SECONDS:
        return _hosted(
            SelectionReason.STATUS_STALE,
            f"MACOS_RUNNER_STATUS is stale (age={age_s:.0f}s > {STATUS_MAX_AGE_SECONDS}s)",
            busy=busy_val,
            age_seconds=age_s,
        )
    if age_s < -STATUS_MAX_FUTURE_SKEW_SECONDS:
        return _hosted(
            SelectionReason.STATUS_FUTURE_SKEW,
            f"MACOS_RUNNER_STATUS.checked_at is {-age_s:.0f}s in the future",
            busy=busy_val,
            age_seconds=age_s,
        )

    busy_note = f", busy={busy_val}" if busy_val is not None else ""
    return RunnerDecision(
        runs_on=labels,
        self_hosted=True,
        reason=SelectionReason.SELF_HOSTED_ONLINE,
        detail=f"selected self-hosted macOS runner {list(labels)} (age={age_s:.0f}s{busy_note})",
        busy=busy_val,
        age_seconds=age_s,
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
    parser.add_argument("--now", type=float, default=None, help="override current Unix timestamp (seconds, for tests)")
    parser.add_argument("--github-output", type=Path, default=None, help="path to GITHUB_OUTPUT file")
    return parser


def main(argv: Sequence[str] | None = None, env: Mapping[str, str] = os.environ) -> int:
    args = build_parser().parse_args(argv)
    if args.allowed_ref is None and args.allowed_ref_prefix is None:
        print("error: supply --allowed-ref or --allowed-ref-prefix", file=sys.stderr)
        return 2

    decision = select_macos_runner(
        event_name=env.get("GITHUB_EVENT_NAME", ""),
        ref=env.get("GITHUB_REF", ""),
        allowed_ref=args.allowed_ref,
        allowed_ref_prefix=args.allowed_ref_prefix,
        status_raw=env.get("MACOS_RUNNER_STATUS"),
        disabled_raw=env.get("MACOS_RUNNER_DISABLED"),
        labels_raw=env.get("MACOS_RUNNER_LABELS"),
        attempt=_parse_attempt(env.get("GITHUB_RUN_ATTEMPT")),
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
