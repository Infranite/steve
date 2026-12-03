#!/usr/bin/env python3
"""Unit and CLI tests for scripts/select-macos-runner.py."""
from __future__ import annotations

import contextlib
import importlib.util
import io
import json
from pathlib import Path
import sys
import tempfile
import unittest
import urllib.error

sys.dont_write_bytecode = True

SCRIPT = Path(__file__).with_name("select-macos-runner.py")
spec = importlib.util.spec_from_file_location("select_macos_runner", SCRIPT)
assert spec is not None and spec.loader is not None
sel = importlib.util.module_from_spec(spec)
sys.modules[spec.name] = sel
spec.loader.exec_module(sel)

NOW = 1_800_000_000.0


def status_json(online: object = True, busy: object = False, checked_at: object = NOW - 30) -> str:
    return json.dumps({"online": online, "busy": busy, "checked_at": checked_at})


class SelectMacosRunnerTests(unittest.TestCase):
    def test_online_and_fresh_on_main_push_selects_self_hosted_with_one_shard(self) -> None:
        dec = sel.select_macos_runner(
            event_name="push",
            ref="refs/heads/main",
            allowed_ref="refs/heads/main",
            status_raw=status_json(online=True, busy=False, checked_at=NOW - 30),
            now=NOW,
        )
        self.assertTrue(dec.self_hosted)
        self.assertEqual(sel.DEFAULT_SELF_HOSTED_LABELS, ("self-hosted", "macOS", "ARM64"))
        self.assertEqual(dec.runs_on, sel.DEFAULT_SELF_HOSTED_LABELS)
        self.assertEqual(dec.reason, sel.SelectionReason.SELF_HOSTED_ONLINE)

        outputs = sel.build_outputs(
            dec,
            mode="ci",
            rust_test_shards_raw='{"ubuntu-22.04": 4, "macos-15": 2}',
        )
        self.assertEqual(json.loads(outputs["macos_runs_on"]), list(sel.DEFAULT_SELF_HOSTED_LABELS))
        self.assertEqual(outputs["macos_self_hosted"], "true")
        self.assertEqual(outputs["macos_shard_count"], "1")
        self.assertEqual(json.loads(outputs["macos_shards"]), [{"shard": 1, "shards": 1}])
        self.assertEqual(len(json.loads(outputs["linux_shards"])), 4)

    def test_online_busy_and_exact_max_age_boundary_still_select_self_hosted(self) -> None:
        dec = sel.select_macos_runner(
            event_name="push",
            ref="refs/heads/main",
            allowed_ref="refs/heads/main",
            status_raw=status_json(online=True, busy=True, checked_at=NOW - sel.STATUS_MAX_AGE_SECONDS),
            now=NOW,
        )
        self.assertTrue(dec.self_hosted)
        self.assertTrue(dec.busy)

    def test_offline_stale_missing_malformed_and_future_skew_fall_back_to_hosted(self) -> None:
        cases = [
            ("offline", status_json(online=False, checked_at=NOW - 10), sel.SelectionReason.RUNNER_OFFLINE),
            (
                "stale_by_1s",
                status_json(online=True, checked_at=NOW - sel.STATUS_MAX_AGE_SECONDS - 1),
                sel.SelectionReason.STATUS_STALE,
            ),
            (
                "future_skew",
                status_json(online=True, checked_at=NOW + sel.STATUS_MAX_FUTURE_SKEW_SECONDS + 1),
                sel.SelectionReason.STATUS_FUTURE_SKEW,
            ),
            ("missing", None, sel.SelectionReason.STATUS_MISSING),
            ("empty", "   ", sel.SelectionReason.STATUS_MISSING),
            ("invalid_json", "{not-json", sel.SelectionReason.STATUS_INVALID),
            ("non_object", "[1,2,3]", sel.SelectionReason.STATUS_INVALID),
            ("online_int", status_json(online=1, checked_at=NOW - 10), sel.SelectionReason.STATUS_INVALID),
            ("busy_str", status_json(online=True, busy="yes", checked_at=NOW - 10), sel.SelectionReason.STATUS_INVALID),
            ("checked_at_bool", status_json(online=True, checked_at=True), sel.SelectionReason.STATUS_INVALID),
            ("checked_at_missing", json.dumps({"online": True}), sel.SelectionReason.STATUS_INVALID),
        ]
        for label, raw, expected_reason in cases:
            with self.subTest(case=label):
                dec = sel.select_macos_runner(
                    event_name="push",
                    ref="refs/heads/main",
                    allowed_ref="refs/heads/main",
                    status_raw=raw,
                    now=NOW,
                )
                self.assertFalse(dec.self_hosted)
                self.assertEqual(dec.runs_on, sel.HOSTED_MACOS_RUNNER)
                self.assertEqual(dec.reason, expected_reason)

    def test_kill_switch_forces_hosted_macos(self) -> None:
        for val in ("1", "true", "TRUE", "yes", "on"):
            with self.subTest(disabled=val):
                dec = sel.select_macos_runner(
                    event_name="push",
                    ref="refs/heads/main",
                    allowed_ref="refs/heads/main",
                    status_raw=status_json(online=True, checked_at=NOW - 5),
                    disabled_raw=val,
                    now=NOW,
                )
                self.assertFalse(dec.self_hosted)
                self.assertEqual(dec.reason, sel.SelectionReason.DISABLED_BY_VAR)

        for val in ("0", "", "false"):
            with self.subTest(enabled=val):
                dec = sel.select_macos_runner(
                    event_name="push",
                    ref="refs/heads/main",
                    allowed_ref="refs/heads/main",
                    status_raw=status_json(online=True, checked_at=NOW - 5),
                    disabled_raw=val,
                    now=NOW,
                )
                self.assertTrue(dec.self_hosted)

    def test_pull_request_merge_group_and_untrusted_refs_never_use_self_hosted(self) -> None:
        for event in ("pull_request", "pull_request_target", "merge_group", "workflow_dispatch"):
            with self.subTest(event=event):
                dec = sel.select_macos_runner(
                    event_name=event,
                    ref="refs/heads/main",
                    allowed_ref="refs/heads/main",
                    status_raw=status_json(online=True, checked_at=NOW - 5),
                    now=NOW,
                )
                self.assertFalse(dec.self_hosted)
                self.assertEqual(dec.reason, sel.SelectionReason.UNTRUSTED_EVENT)

        other_branch = sel.select_macos_runner(
            event_name="push",
            ref="refs/heads/feature",
            allowed_ref="refs/heads/main",
            status_raw=status_json(online=True, checked_at=NOW - 5),
            now=NOW,
        )
        self.assertFalse(other_branch.self_hosted)
        self.assertEqual(other_branch.reason, sel.SelectionReason.UNTRUSTED_REF)

    def test_rerun_attempt_always_falls_back_to_hosted(self) -> None:
        dec = sel.select_macos_runner(
            event_name="push",
            ref="refs/heads/main",
            allowed_ref="refs/heads/main",
            status_raw=status_json(online=True, checked_at=NOW - 5),
            attempt=2,
            now=NOW,
        )
        self.assertFalse(dec.self_hosted)
        self.assertEqual(dec.runs_on, sel.HOSTED_MACOS_RUNNER)
        self.assertEqual(dec.reason, sel.SelectionReason.RERUN_FALLBACK_TO_HOSTED)

    def test_release_mode_matrix_and_cli_github_output(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            out_file = Path(tmp) / "gh_output.txt"
            env = {
                "GITHUB_EVENT_NAME": "push",
                "GITHUB_REF": "refs/tags/v0.23.0",
                "GITHUB_RUN_ATTEMPT": "1",
                "MACOS_RUNNER_STATUS": status_json(online=True, checked_at=NOW - 10),
                "GITHUB_OUTPUT": str(out_file),
            }
            buf = io.StringIO()
            with contextlib.redirect_stdout(buf):
                rc = sel.main(["--mode", "release", "--allowed-ref-prefix", "refs/tags/v", "--now", str(NOW)], env=env)
            self.assertEqual(rc, 0)
            parsed = dict(line.split("=", 1) for line in out_file.read_text(encoding="utf-8").splitlines())
            self.assertEqual(parsed["macos_self_hosted"], "true")
            matrix = json.loads(parsed["release_matrix"])
            self.assertEqual(len(matrix), 2)
            self.assertEqual(matrix[0], {"runner": "ubuntu-22.04", "target": "x86_64-unknown-linux-gnu", "self_hosted": False})
            self.assertEqual(
                matrix[1],
                {
                    "runner": list(sel.DEFAULT_SELF_HOSTED_LABELS),
                    "target": "aarch64-apple-darwin",
                    "self_hosted": True,
                },
            )

    def test_custom_labels_override_and_invalid_labels_fail_closed(self) -> None:
        dec = sel.select_macos_runner(
            event_name="push",
            ref="refs/heads/main",
            allowed_ref="refs/heads/main",
            status_raw=status_json(online=True, checked_at=NOW - 10),
            labels_raw='["self-hosted", "macOS", "ARM64", "custom-mac"]',
            now=NOW,
        )
        self.assertTrue(dec.self_hosted)
        self.assertEqual(dec.runs_on, ("self-hosted", "macOS", "ARM64", "custom-mac"))

        bad = sel.select_macos_runner(
            event_name="push",
            ref="refs/heads/main",
            allowed_ref="refs/heads/main",
            status_raw=status_json(online=True, checked_at=NOW - 10),
            labels_raw='["macOS", "ARM64"]',  # missing 'self-hosted'
            now=NOW,
        )
        self.assertFalse(bad.self_hosted)
        self.assertEqual(bad.reason, sel.SelectionReason.INVALID_LABELS)

    def test_queued_main_run_stays_fresh_against_run_created_at(self) -> None:
        # Mirrors run 47031099114: status checked 56 s before run creation, then job waited
        # ~11 min in the main concurrency queue before `rust-plan` started.
        run_created = 1_796_270_013.0  # 2026-12-03T03:53:33Z
        checked_at = 1_796_269_957.0   # 56 s before run creation
        job_now = 1_796_270_665.0      # 708 s after checked_at (652 s queue wait)

        without_ref = sel.select_macos_runner(
            event_name="push",
            ref="refs/heads/main",
            allowed_ref="refs/heads/main",
            status_raw=status_json(online=True, busy=False, checked_at=checked_at),
            now=job_now,
        )
        self.assertFalse(without_ref.self_hosted)
        self.assertEqual(without_ref.reason, sel.SelectionReason.STATUS_STALE)

        with_ref = sel.select_macos_runner(
            event_name="push",
            ref="refs/heads/main",
            allowed_ref="refs/heads/main",
            status_raw=status_json(online=True, busy=False, checked_at=checked_at),
            reference_time=run_created,
            now=job_now,
        )
        self.assertTrue(with_ref.self_hosted)
        self.assertEqual(with_ref.reason, sel.SelectionReason.SELF_HOSTED_ONLINE)
        self.assertEqual(with_ref.age_seconds, 56.0)
        self.assertEqual(with_ref.wall_age_seconds, 708.0)
        self.assertIn("at run creation", with_ref.detail)
        self.assertIn("queue_wait=652s", with_ref.detail)

    def test_stale_at_run_creation_absolute_cap_and_ref_future_skew_fail_closed(self) -> None:
        run_created = NOW - 600.0

        # Stale already when the run was created (> 300 s before run_created).
        stale_at_create = sel.select_macos_runner(
            event_name="push",
            ref="refs/heads/main",
            allowed_ref="refs/heads/main",
            status_raw=status_json(online=True, checked_at=run_created - sel.STATUS_MAX_AGE_SECONDS - 1),
            reference_time=run_created,
            now=NOW,
        )
        self.assertFalse(stale_at_create.self_hosted)
        self.assertEqual(stale_at_create.reason, sel.SelectionReason.STATUS_STALE)
        self.assertIn("stale at run creation", stale_at_create.detail)

        # Fresh at run creation (50 s old), but waited past the 30-min absolute wall-clock cap.
        old_run_created = NOW - sel.STATUS_ABSOLUTE_MAX_AGE_SECONDS + 49.0
        exceeded_cap = sel.select_macos_runner(
            event_name="push",
            ref="refs/heads/main",
            allowed_ref="refs/heads/main",
            status_raw=status_json(online=True, checked_at=old_run_created - 50.0),
            reference_time=old_run_created,
            now=NOW,
        )
        self.assertFalse(exceeded_cap.self_hosted)
        self.assertEqual(exceeded_cap.reason, sel.SelectionReason.STATUS_STALE)
        self.assertIn("absolute age cap", exceeded_cap.detail)

        # Exact 30-min wall-clock boundary stays eligible when fresh at run creation.
        boundary_run_created = NOW - sel.STATUS_ABSOLUTE_MAX_AGE_SECONDS + 50.0
        at_cap = sel.select_macos_runner(
            event_name="push",
            ref="refs/heads/main",
            allowed_ref="refs/heads/main",
            status_raw=status_json(online=True, checked_at=boundary_run_created - 50.0),
            reference_time=boundary_run_created,
            now=NOW,
        )
        self.assertTrue(at_cap.self_hosted)
        self.assertEqual(at_cap.wall_age_seconds, float(sel.STATUS_ABSOLUTE_MAX_AGE_SECONDS))

        # Status timestamp far ahead of run_created fails closed even if `now` has caught up.
        future_vs_create = sel.select_macos_runner(
            event_name="push",
            ref="refs/heads/main",
            allowed_ref="refs/heads/main",
            status_raw=status_json(
                online=True,
                checked_at=run_created + sel.STATUS_MAX_FUTURE_SKEW_SECONDS + 1,
            ),
            reference_time=run_created,
            now=NOW,
        )
        self.assertFalse(future_vs_create.self_hosted)
        self.assertEqual(future_vs_create.reason, sel.SelectionReason.STATUS_FUTURE_SKEW)

    def test_parse_timestamp_formats(self) -> None:
        self.assertEqual(sel.parse_timestamp("2026-12-03T03:53:33Z"), 1_796_270_013.0)
        self.assertEqual(sel.parse_timestamp("2026-12-03T11:53:33+08:00"), 1_796_270_013.0)
        self.assertEqual(sel.parse_timestamp("1796270013"), 1_796_270_013.0)
        self.assertEqual(sel.parse_timestamp(1_796_270_013), 1_796_270_013.0)
        for bad in (None, "", "   ", True, float("nan"), float("inf"), "2026-12-03T03:53:33", "not-a-ts"):
            with self.subTest(bad=bad):
                self.assertIsNone(sel.parse_timestamp(bad))

    def test_cli_fetches_run_created_at_from_github_api_with_retry_and_fallback(self) -> None:
        class FakeResponse(io.BytesIO):
            def __enter__(self) -> FakeResponse:
                return self

            def __exit__(self, *_exc: object) -> None:
                self.close()

        calls: list[tuple[str, str | None]] = []
        sleeps: list[float] = []

        def flaky_opener(req: object, timeout: float = 0) -> FakeResponse:
            calls.append((req.full_url, req.get_header("Authorization")))  # type: ignore[attr-defined]
            if len(calls) == 1:
                raise urllib.error.HTTPError(req.full_url, 502, "Bad Gateway", hdrs=None, fp=None)  # type: ignore[attr-defined]
            return FakeResponse(json.dumps({"created_at": "2026-12-03T03:53:33Z"}).encode("utf-8"))

        with tempfile.TemporaryDirectory() as tmp:
            out_file = Path(tmp) / "gh_output.txt"
            env = {
                "GITHUB_EVENT_NAME": "push",
                "GITHUB_REF": "refs/heads/main",
                "GITHUB_RUN_ATTEMPT": "1",
                "GITHUB_REPOSITORY": "Infranite/steve",
                "GITHUB_RUN_ID": "47031099114",
                "GITHUB_TOKEN": "tok-123",
                "MACOS_RUNNER_STATUS": status_json(online=True, busy=False, checked_at=1_796_269_957),
                "GITHUB_OUTPUT": str(out_file),
            }
            stdout_buf = io.StringIO()
            with contextlib.redirect_stdout(stdout_buf):
                rc = sel.main(
                    ["--mode", "ci", "--allowed-ref", "refs/heads/main", "--now", "1796270665"],
                    env=env,
                    opener=flaky_opener,
                    sleep=sleeps.append,
                )
            self.assertEqual(rc, 0)
            self.assertEqual(len(calls), 2)
            self.assertEqual(
                calls[0],
                ("https://api.github.com/repos/Infranite/steve/actions/runs/47031099114", "Bearer tok-123"),
            )
            self.assertEqual(sleeps, [sel.RUN_API_RETRY_DELAY_SECONDS])
            parsed = dict(line.split("=", 1) for line in out_file.read_text(encoding="utf-8").splitlines())
            self.assertEqual(parsed["macos_self_hosted"], "true")
            self.assertEqual(parsed["macos_reason"], "self_hosted_online")

            # Explicit `--reference-time` avoids API call altogether.
            calls.clear()
            out_file2 = Path(tmp) / "gh_output2.txt"
            env2 = dict(env, GITHUB_OUTPUT=str(out_file2))
            with contextlib.redirect_stdout(io.StringIO()):
                rc2 = sel.main(
                    [
                        "--mode",
                        "ci",
                        "--allowed-ref",
                        "refs/heads/main",
                        "--reference-time",
                        "2026-12-03T03:53:33Z",
                        "--now",
                        "1796270665",
                    ],
                    env=env2,
                    opener=flaky_opener,
                )
            self.assertEqual(rc2, 0)
            self.assertEqual(calls, [])
            parsed2 = dict(line.split("=", 1) for line in out_file2.read_text(encoding="utf-8").splitlines())
            self.assertEqual(parsed2["macos_self_hosted"], "true")

            # Untrusted PR, rerun attempt, and kill switch never hit the GitHub API.
            for label, override in (
                ("pr", {"GITHUB_EVENT_NAME": "pull_request"}),
                ("rerun", {"GITHUB_RUN_ATTEMPT": "2"}),
                ("disabled", {"MACOS_RUNNER_DISABLED": "1"}),
            ):
                with self.subTest(no_api=label):
                    calls.clear()
                    env_skip = dict(env, **override)
                    env_skip.pop("GITHUB_OUTPUT", None)
                    with contextlib.redirect_stdout(io.StringIO()):
                        rc_skip = sel.main(
                            ["--mode", "ci", "--allowed-ref", "refs/heads/main", "--now", "1796270665"],
                            env=env_skip,
                            opener=flaky_opener,
                        )
                    self.assertEqual(rc_skip, 0)
                    self.assertEqual(calls, [])

            # API failure falls back softly to `now` (fail-closed when queued > 5 min).
            def failing_opener(req: object, timeout: float = 0) -> object:
                raise urllib.error.HTTPError(req.full_url, 403, "Forbidden", hdrs=None, fp=None)  # type: ignore[attr-defined]

            out_file3 = Path(tmp) / "gh_output3.txt"
            env3 = dict(env, GITHUB_OUTPUT=str(out_file3))
            err_buf = io.StringIO()
            with contextlib.redirect_stdout(io.StringIO()), contextlib.redirect_stderr(err_buf):
                rc3 = sel.main(
                    ["--mode", "ci", "--allowed-ref", "refs/heads/main", "--now", "1796270665"],
                    env=env3,
                    opener=failing_opener,
                )
            self.assertEqual(rc3, 0)
            self.assertIn("HTTP 403", err_buf.getvalue())
            parsed3 = dict(line.split("=", 1) for line in out_file3.read_text(encoding="utf-8").splitlines())
            self.assertEqual(parsed3["macos_self_hosted"], "false")
            self.assertEqual(parsed3["macos_reason"], "status_stale")


if __name__ == "__main__":
    unittest.main()
