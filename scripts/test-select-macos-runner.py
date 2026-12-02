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


if __name__ == "__main__":
    unittest.main()
