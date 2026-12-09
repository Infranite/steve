#!/usr/bin/env python3
"""Regression checks for incomplete, overlapping or accidentally widened CI shards."""
import copy
import importlib.util
import json
from pathlib import Path
import subprocess
import sys
import tempfile
import unittest
import xml.etree.ElementTree as ET

SCRIPT = Path(__file__).with_name("nextest-partitions.py")
spec = importlib.util.spec_from_file_location("partitions", SCRIPT)
assert spec is not None and spec.loader is not None
partitions = importlib.util.module_from_spec(spec)
sys.modules[spec.name] = partitions
spec.loader.exec_module(partitions)


def case(ignored=False, selected=True):
    match = {"status": "matches"} if selected and not ignored else {
        "status": "mismatch", "reason": "ignored" if ignored else "partition"}
    return {"kind": "test", "ignored": ignored, "filter-match": match}


def listing():
    suites = {}
    for binary in ("pkg::first", "pkg::second", "pkg::empty"):
        suites[binary] = {"binary-id": binary, "status": "listed", "package-name": "pkg",
                          "binary-name": binary.split("::")[1], "kind": "test",
                          "build-platform": "target", "testcases": {}}
    suites["pkg::first"]["testcases"] = {"same_name": case(), "opt_in": case(ignored=True)}
    suites["pkg::second"]["testcases"] = {"same_name": case()}
    return {"test-count": 3, "rust-suites": suites}


class Tests(unittest.TestCase):
    def setUp(self):
        self.temp = tempfile.TemporaryDirectory()
        self.addCleanup(self.temp.cleanup)
        self.full = listing()
        self.parts = [copy.deepcopy(self.full), copy.deepcopy(self.full)]
        self.parts[0]["rust-suites"]["pkg::second"]["testcases"]["same_name"] = case(selected=False)
        self.parts[1]["rust-suites"]["pkg::first"]["testcases"]["same_name"] = case(selected=False)

    def files(self):
        files = []
        for index, data in enumerate([self.full, *self.parts]):
            path = Path(self.temp.name) / f"{index}.json"
            path.write_text(json.dumps(data), encoding="utf-8")
            files.append(path)
        return files

    def verify(self):
        full, *parts = self.files()
        return partitions.verify(full, parts)

    def test_same_test_name_in_different_binaries_is_not_a_duplicate(self):
        self.assertEqual(self.verify(), dict(coverage="exactly-once", binaries=3, total=3,
                                            ignored=1, selected=2, partitions=[1, 1]))

    def test_duplicate_and_missing_cancelled_counts_are_rejected(self):
        self.parts[1] = copy.deepcopy(self.parts[0])
        with self.assertRaisesRegex(partitions.Invalid, r"missing=1.*duplicated=1"):
            self.verify()

    def test_missing_test_inventory_is_rejected_even_when_unselected(self):
        del self.parts[0]["rust-suites"]["pkg::second"]["testcases"]["same_name"]
        self.parts[0]["test-count"] = 2
        with self.assertRaisesRegex(partitions.Invalid, "test inventory"):
            self.verify()

    def test_missing_empty_binary_is_rejected(self):
        del self.parts[0]["rust-suites"]["pkg::empty"]
        with self.assertRaisesRegex(partitions.Invalid, "binary inventory"):
            self.verify()

    def test_filtered_full_list_cannot_hide_missing_coverage(self):
        self.full["rust-suites"]["pkg::first"]["testcases"]["same_name"] = case(selected=False)
        with self.assertRaisesRegex(partitions.Invalid, "unexpected filter"):
            self.verify()

    def test_ignored_test_cannot_be_enabled_or_reclassified(self):
        for altered in [case(ignored=False), {**case(ignored=True), "filter-match": {"status": "matches"}}]:
            with self.subTest(altered=altered):
                self.parts[0]["rust-suites"]["pkg::first"]["testcases"]["opt_in"] = altered
                with self.assertRaises(partitions.Invalid):
                    self.verify()

    def test_malformed_or_incomplete_list_fails_closed(self):
        for change in [lambda data: data.update({"test-count": 99}),
                       lambda data: data["rust-suites"]["pkg::first"].update({"status": "skipped"}),
                       lambda data: data["rust-suites"]["pkg::first"]["testcases"]["same_name"].pop("filter-match")]:
            with self.subTest(change=change):
                original = copy.deepcopy(self.parts[0])
                change(self.parts[0])
                with self.assertRaises(partitions.Invalid):
                    self.verify()
                self.parts[0] = original

    def test_duplicate_json_keys_are_not_silently_overwritten(self):
        full, *parts = self.files()
        full.write_text('{"rust-suites":{},"rust-suites":{}}', encoding="utf-8")
        with self.assertRaisesRegex(partitions.Invalid, "duplicate JSON key"):
            partitions.verify(full, parts)

    def test_command_failure_propagates_and_success_reports_counts(self):
        full, *parts = self.files()
        result = subprocess.run([sys.executable, str(SCRIPT), str(full), *map(str, parts)],
                                capture_output=True, text=True)
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(json.loads(result.stdout)["partitions"], [1, 1])
        result = subprocess.run([sys.executable, str(SCRIPT), str(full), str(parts[0])],
                                capture_output=True, text=True)
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("missing=1", result.stderr)

    def report(self, index, cases, issue=None):
        root = ET.Element("testsuites", tests=str(len(cases)), failures="0", errors="0", skipped="0")
        for binary, name in cases:
            child = ET.SubElement(root, "testcase", classname=binary, name=name)
            if issue:
                ET.SubElement(child, issue)
        path = Path(self.temp.name) / f"junit-{index}.xml"
        ET.ElementTree(root).write(path)
        return path

    def test_junit_proves_actual_execution_and_rejects_incomplete_or_extra_cases(self):
        full, *parts = self.files()
        first = ("pkg::first", "same_name")
        second = ("pkg::second", "same_name")
        reports = [self.report(0, [first]), self.report(1, [second])]
        self.assertEqual(partitions.verify(full, parts, reports)["execution"],
                         "all-selected-passed-first-try")
        for actual in [[], [first, first], [second], [first, second]]:
            with self.subTest(actual=actual):
                reports[0] = self.report(0, actual)
                with self.assertRaises(partitions.Invalid):
                    partitions.verify(full, parts, reports)
        with self.assertRaisesRegex(partitions.Invalid, "one --junit"):
            partitions.verify(full, parts, reports[:1])

    def test_one_unpartitioned_run_is_checked_against_its_own_full_list(self):
        full = self.files()[0]
        first = ("pkg::first", "same_name")
        second = ("pkg::second", "same_name")
        result = partitions.verify(full, [full], [self.report(0, [first, second])])
        self.assertEqual((result["partitions"], result["execution"]),
                         ([2], "all-selected-passed-first-try"))
        for actual in [[first], [first, second, ("pkg::first", "opt_in")]]:
            with self.subTest(actual=actual):
                with self.assertRaisesRegex(partitions.Invalid, "differs from selection"):
                    partitions.verify(full, [full], [self.report(0, actual)])

    def test_shards_built_on_their_own_runners_match_the_first_shards_list(self):
        # Each CI shard lists its own build: only where the binaries lie may differ, and that is not
        # part of a test's identity; what each binary is must not.
        for binary, suite in self.full["rust-suites"].items():
            suite.update({"binary-path": f"/first/target/debug/deps/{binary}", "cwd": "/first/crate"})
        for part in self.parts:
            for binary, suite in part["rust-suites"].items():
                suite.update({"binary-path": f"/shard/target/debug/deps/{binary}", "cwd": "/shard/crate"})
        self.assertEqual(self.verify()["coverage"], "exactly-once")
        self.parts[1]["rust-suites"]["pkg::first"]["kind"] = "lib"
        with self.assertRaisesRegex(partitions.Invalid, "binary inventory"):
            self.verify()

    def test_command_takes_every_shards_list_then_every_shards_report_as_ci_passes_them(self):
        full, *parts = self.files()
        reports = [self.report(0, [("pkg::first", "same_name")]), self.report(1, [("pkg::second", "same_name")])]
        command = [sys.executable, str(SCRIPT), str(full), *map(str, parts)]
        result = subprocess.run(command + [arg for path in reports for arg in ("--junit", str(path))],
                                capture_output=True, text=True)
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(json.loads(result.stdout)["execution"], "all-selected-passed-first-try")
        # Reports in the wrong shard order, or one shard's report missing, fail.
        for junit in ([reports[1], reports[0]], reports[:1]):
            with self.subTest(junit=junit):
                result = subprocess.run(command + [arg for path in junit for arg in ("--junit", str(path))],
                                        capture_output=True, text=True)
                self.assertNotEqual(result.returncode, 0)

    def test_junit_rejects_failure_skip_and_retry_history(self):
        for issue in ["failure", "error", "skipped", "flakyFailure", "flakyError", "rerunFailure", "rerunError"]:
            with self.subTest(issue=issue):
                key = ("pkg::first", "same_name")
                report = self.report(0, [key], issue)
                with self.assertRaisesRegex(partitions.Invalid, "first try"):
                    partitions.verify_junit(report, {key})

    def test_min_expected_shard_tests_scales_deterministically(self):
        self.assertEqual(partitions.min_expected_shard_tests(5721, 1), 5721)
        self.assertEqual(partitions.min_expected_shard_tests(5721, 2), 1430)
        self.assertEqual(partitions.min_expected_shard_tests(5721, 4), 715)
        self.assertEqual(partitions.min_expected_shard_tests(20, 4), 2)
        for bad_args in [(0, 4), (-1, 4), (10, 0), (10, -2)]:
            with self.subTest(bad_args=bad_args), self.assertRaises(partitions.Invalid):
                partitions.min_expected_shard_tests(*bad_args)

    def test_summarize_full_writes_github_outputs(self):
        full = self.files()[0]
        gh_out = Path(self.temp.name) / "github_output.txt"
        result = subprocess.run(
            [sys.executable, str(SCRIPT), "--summarize-full", str(full), "--github-output", str(gh_out)],
            capture_output=True,
            text=True,
        )
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(
            json.loads(result.stdout),
            dict(binaries=3, total=3, ignored=1, selected=2),
        )
        self.assertEqual(
            gh_out.read_text(encoding="utf-8").splitlines(),
            ["binaries=3", "total_tests=3", "selected_tests=2"],
        )

    def test_verify_shard_checks_inventory_share_floor_and_junit(self):
        # Build a 20-test suite across 2 shards (mean 10/shard, floor = floor(10 * 0.5) = 5).
        def build_shard_list(selected_count, *, total_cases=20, include_empty_bin=True):
            suites = {
                "pkg::main": {
                    "binary-id": "pkg::main",
                    "status": "listed",
                    "package-name": "pkg",
                    "binary-name": "main",
                    "kind": "test",
                    "build-platform": "target",
                    "testcases": {
                        f"t{i}": case(selected=(i < selected_count)) for i in range(total_cases)
                    },
                },
            }
            if include_empty_bin:
                suites["pkg::empty"] = {
                    "binary-id": "pkg::empty",
                    "status": "listed",
                    "package-name": "pkg",
                    "binary-name": "empty",
                    "kind": "test",
                    "build-platform": "target",
                    "testcases": {},
                }
            return {"test-count": total_cases, "rust-suites": suites}

        shard_path = Path(self.temp.name) / "shard.json"
        # Healthy shard (10 selected >= 5 min floor) passes both listing-only and JUnit verification.
        shard_path.write_text(json.dumps(build_shard_list(10)), encoding="utf-8")
        selected_keys = [("pkg::main", f"t{i}") for i in range(10)]
        junit_ok = self.report(10, selected_keys)
        res = partitions.verify_shard(
            shard_path,
            expected_binaries=2,
            expected_total=20,
            expected_selected=20,
            shard_count=2,
            junit_path=junit_ok,
        )
        self.assertEqual(res["selected"], 10)
        self.assertEqual(res["min_expected"], 5)
        self.assertEqual(res["executed"], 10)
        self.assertEqual(res["execution"], "all-selected-passed-first-try")

        # Shard selecting 4 tests (< 5 min floor) fails closed immediately.
        shard_path.write_text(json.dumps(build_shard_list(4)), encoding="utf-8")
        with self.assertRaisesRegex(partitions.Invalid, r"selected only 4 tests, below minimum 5"):
            partitions.verify_shard(
                shard_path, expected_binaries=2, expected_total=20, expected_selected=20, shard_count=2
            )

        # Missing even 1 test from full inventory (19 vs 20) fails closed even if 10 tests selected.
        shard_path.write_text(json.dumps(build_shard_list(10, total_cases=19)), encoding="utf-8")
        with self.assertRaisesRegex(partitions.Invalid, r"full test inventory mismatch.*19.*20"):
            partitions.verify_shard(
                shard_path, expected_binaries=2, expected_total=20, expected_selected=20, shard_count=2
            )

        # Missing binary (1 vs 2) fails closed.
        shard_path.write_text(json.dumps(build_shard_list(10, include_empty_bin=False)), encoding="utf-8")
        with self.assertRaisesRegex(partitions.Invalid, r"binary count mismatch.*1.*2"):
            partitions.verify_shard(
                shard_path, expected_binaries=2, expected_total=20, expected_selected=20, shard_count=2
            )

        # JUnit executing fewer tests than selected fails closed (blocks false-green executions).
        shard_path.write_text(json.dumps(build_shard_list(10)), encoding="utf-8")
        junit_short = self.report(11, selected_keys[:3])
        with self.assertRaisesRegex(partitions.Invalid, r"differs from selection"):
            partitions.verify_shard(
                shard_path,
                expected_binaries=2,
                expected_total=20,
                expected_selected=20,
                shard_count=2,
                junit_path=junit_short,
            )

        # CLI `--check-shard` exit codes propagate cleanly.
        cli_ok = subprocess.run(
            [
                sys.executable,
                str(SCRIPT),
                "--check-shard",
                str(shard_path),
                "--expected-binaries",
                "2",
                "--expected-total",
                "20",
                "--expected-selected",
                "20",
                "--shards",
                "2",
                "--junit",
                str(junit_ok),
            ],
            capture_output=True,
            text=True,
        )
        self.assertEqual(cli_ok.returncode, 0, cli_ok.stderr)
        self.assertEqual(json.loads(cli_ok.stdout)["executed"], 10)

        cli_bad = subprocess.run(
            [
                sys.executable,
                str(SCRIPT),
                "--check-shard",
                str(shard_path),
                "--expected-binaries",
                "2",
                "--expected-total",
                "20",
                "--expected-selected",
                "20",
                "--shards",
                "2",
                "--junit",
                str(junit_short),
            ],
            capture_output=True,
            text=True,
        )
        self.assertNotEqual(cli_bad.returncode, 0)
        self.assertIn("differs from selection", cli_bad.stderr)


class WorkflowArchiveTests(unittest.TestCase):
    CI_WORKFLOW = Path(__file__).resolve().parents[1] / ".github/workflows/ci.yml"
    ALL_GATE_JOBS = (
        "changes",
        "scripts",
        "web-build",
        "web",
        "browser-extended",
        "rust-plan",
        "rust-build-linux",
        "rust-lint",
        "rust-build-macos",
        "rust-test-linux",
        "rust-test-macos",
        "rust-linux",
        "rust-macos",
        "apple",
        "postgres-contract",
        "release-check",
    )

    @classmethod
    def setUpClass(cls):
        cls.text = cls.CI_WORKFLOW.read_text(encoding="utf-8")

    def job_block(self, name):
        import re
        match = re.search(rf"^  {re.escape(name)}:\n(?P<body>(?:^(?:    .*|\s*)\n)*)", self.text, re.MULTILINE)
        self.assertIsNotNone(match, f"job {name!r} missing from ci.yml")
        return match.group("body")

    def run_gate(self, event_name, overrides=None, *, changes_result="success", changes_outputs=None):
        import os
        import re
        import textwrap
        from unittest.mock import patch

        gate = self.job_block("test")
        match = re.search(r"python3 - <<'PY'\n(?P<code>.*?)\n\s+PY\b", gate, re.DOTALL)
        self.assertIsNotNone(match, "inline CI gate script missing")
        code = compile(textwrap.dedent(match.group("code")), str(self.CI_WORKFLOW), "exec")
        results = {job: {"result": "success", "outputs": {}} for job in self.ALL_GATE_JOBS}
        results["changes"] = {
            "result": changes_result,
            "outputs": {} if changes_outputs is None else dict(changes_outputs),
        }
        for job, status in (overrides or {}).items():
            results[job] = {"result": status, "outputs": {}}
        with patch.dict(os.environ, {"EVENT_NAME": event_name, "RESULTS": json.dumps(results)}, clear=False):
            exec(code, {})

    def test_ci_workflow_builds_once_per_platform_and_runs_archive_shards(self):
        import re

        shards_match = re.search(r"RUST_TEST_SHARDS:\s*'([^']+)'", self.text)
        self.assertIsNotNone(shards_match)
        self.assertEqual(json.loads(shards_match.group(1)), {"ubuntu-22.04": 4, "macos-15": 2})

        for build_job, runner, min_timeout, archive_arg in (
            ("rust-build-linux", "ubuntu-22.04", 45, "rust-test-archive.tar.zst"),
            ("rust-build-macos", "macos-15", 60, '"$ARCHIVE_FILE"'),
        ):
            body = self.job_block(build_job)
            timeout = re.search(r"^\s+timeout-minutes:\s*(\d+)\b", body, re.MULTILINE)
            self.assertIsNotNone(timeout, f"timeout-minutes missing in {build_job}")
            self.assertGreaterEqual(int(timeout.group(1)), min_timeout)
            self.assertIn("cargo nextest archive", body)
            self.assertIn("--zstd-level 1", body)
            self.assertIn(f"--archive-file {archive_arg}", body)
            self.assertIn(f"python3 scripts/slim-nextest-archive.py repack {archive_arg}", body)
            self.assertIn("full.json", body)
            self.assertIn(
                'python3 scripts/nextest-partitions.py --summarize-full ci-build-artifacts/full.json --github-output "$GITHUB_OUTPUT"',
                body,
            )
            for output_key in ("binaries", "total_tests", "selected_tests"):
                self.assertIn(f"{output_key}: ${{{{ steps.rust-build.outputs.{output_key} }}}}", body)
            self.assertIn("--workspace --doc", body)
            self.assertIn(f"name: rust-archive-{runner}", body)
            self.assertIn("compression-level: 0", body)
            self.assertIn(f"name: rust-build-{runner}", body)
        self.assertIn("retention-days: 2", self.job_block("rust-build-macos"))

        for test_job, build_job, runner, min_timeout in (
            ("rust-test-linux", "rust-build-linux", "ubuntu-22.04", 45),
            ("rust-test-macos", "rust-build-macos", "macos-15", 45),
        ):
            body = self.job_block(test_job)
            timeout = re.search(r"^\s+timeout-minutes:\s*(\d+)\b", body, re.MULTILINE)
            self.assertIsNotNone(timeout, f"timeout-minutes missing in {test_job}")
            self.assertGreaterEqual(int(timeout.group(1)), min_timeout)
            self.assertIn(build_job, body)
            self.assertNotIn("--no-run", body)
            self.assertIn("actions: read", body)
            self.assertIn(f"EXPECTED_BINARIES: ${{{{ needs.{build_job}.outputs.binaries }}}}", body)
            self.assertIn(f"EXPECTED_TOTAL_TESTS: ${{{{ needs.{build_job}.outputs.total_tests }}}}", body)
            self.assertIn(f"EXPECTED_SELECTED_TESTS: ${{{{ needs.{build_job}.outputs.selected_tests }}}}", body)
            # Download uses bounded step timeout + total-budget resumable retry downloader
            # (and is skipped on self-hosted macOS where `self-hosted-local-archive.py` locates the local archive).
            if_line = (
                r"\s+if: \$\{\{ needs\.rust-plan\.outputs\.macos_self_hosted != 'true' \}\}\n"
                if test_job == "rust-test-macos"
                else ""
            )
            self.assertRegex(
                body,
                rf"(?s)- name: Download compiled Rust test archive\n"
                rf"{if_line}"
                rf"\s+timeout-minutes:\s*15\b.*"
                rf"python3 scripts/download-ci-artifact\.py\s+--name rust-archive-{re.escape(runner)}\s+"
                rf"--expect-file rust-test-archive\.tar\.zst",
            )
            # Extract once via long-distance zstd (`slim-nextest-archive.py extract --remove-archive`),
            # delete the archive immediately (or keep for sibling shards when self-hosted SHARDS > 1),
            # and reuse extracted metadata in both `list` and `run`.
            expected_extract = (
                'python3 scripts/slim-nextest-archive.py extract "${ARCHIVE_FILE:-rust-test-archive.tar.zst}" --to hub-rs --remove-archive'
                if test_job == "rust-test-macos"
                else "python3 scripts/slim-nextest-archive.py extract rust-test-archive.tar.zst --to hub-rs --remove-archive"
            )
            self.assertEqual(body.count(expected_extract), 1)
            self.assertNotIn("--archive-file rust-test-archive.tar.zst", body)
            self.assertEqual(body.count("--binaries-metadata hub-rs/target/nextest/binaries-metadata.json"), 2)
            self.assertIn("--cargo-metadata hub-rs/target/nextest/cargo-metadata.json", body)
            self.assertIn("--target-dir-remap hub-rs/target", body)
            self.assertIn("--workspace-remap hub-rs", body)
            self.assertIn("mkdir -p hub-rs/target/tmp", body)
            self.assertIn('--partition "$PARTITION"', body)
            # Per-shard guard runs twice: immediately after `list.json` and again with `--junit` after `Rust tests`.
            self.assertEqual(body.count("--check-shard ci-artifacts/list.json"), 2)
            self.assertIn("--junit ci-artifacts/junit.xml", body)
            self.assertIn("GITHUB_TOKEN", body)
            self.assertIn("STEVE_CI_TOOL_CACHE", body)
            self.assertIn("STEVE_TEST_REQUIRE_SANDBOX: '1'", body)
            self.assertNotIn("STEVE_TEST_REQUIRE_SANDBOX: '0'", body)

        macos_test = self.job_block("rust-test-macos")
        self.assertIn("max-parallel: 2", macos_test)
        self.assertIn("github.event_name != 'pull_request'", macos_test)

        linux_test = self.job_block("rust-test-linux")
        self.assertRegex(
            linux_test,
            r"(?s)- name: Install bubblewrap for Linux sandbox tests\n"
            r".*?\bbubblewrap\b"
            r".*?\bbwrap --unshare-net\b"
            r".*?- name: Rust tests\n"
            r".*?STEVE_TEST_REQUIRE_SANDBOX:\s*'1'",
        )

        for verify_job, runner in (("rust-linux", "ubuntu-22.04"), ("rust-macos", "macos-15")):
            body = self.job_block(verify_job)
            self.assertIn(f"name: rust-build-{runner}", body)
            self.assertIn(f"pattern: rust-shard-{runner}-*", body)
            self.assertIn("python3 scripts/nextest-partitions.py", body)

    def test_ci_gate_enforces_build_test_and_verify_jobs_across_events(self):
        # Pull request: macOS Rust jobs skipped, Linux build/test/verify succeed -> passes.
        self.run_gate(
            "pull_request",
            {
                "rust-build-macos": "skipped",
                "rust-test-macos": "skipped",
                "rust-macos": "skipped",
                "apple": "skipped",
                "browser-extended": "skipped",
            },
            changes_outputs={"skip": "false", "apple": "false", "web": "false"},
        )
        # Main push: all Linux and macOS build/test/verify jobs succeed -> passes.
        self.run_gate("push", changes_outputs={"skip": "false", "apple": "true", "web": "true"})
        # Release-notes-only push: Rust/Apple/PG/extended/release-check skipped -> passes.
        self.run_gate(
            "push",
            {
                "rust-build-linux": "skipped",
                "rust-lint": "skipped",
                "rust-build-macos": "skipped",
                "rust-test-linux": "skipped",
                "rust-test-macos": "skipped",
                "rust-linux": "skipped",
                "rust-macos": "skipped",
                "apple": "skipped",
                "postgres-contract": "skipped",
                "browser-extended": "skipped",
                "release-check": "skipped",
            },
            changes_outputs={"skip": "true", "apple": "true", "web": "false"},
        )
        # merge_group: changes skipped, every platform job succeeds -> passes.
        self.run_gate("merge_group", changes_result="skipped")

        # Fail-closed cases:
        failing = [
            ("pr_linux_build_failed", "pull_request", {"rust-build-linux": "failure", "rust-test-linux": "skipped", "rust-linux": "skipped", "rust-build-macos": "skipped", "rust-test-macos": "skipped", "rust-macos": "skipped"}),
            ("pr_linux_lint_failed", "pull_request", {"rust-lint": "failure", "rust-build-macos": "skipped", "rust-test-macos": "skipped", "rust-macos": "skipped"}),
            ("pr_linux_verify_failed", "pull_request", {"rust-linux": "failure", "rust-build-macos": "skipped", "rust-test-macos": "skipped", "rust-macos": "skipped"}),
            ("main_macos_build_unacquired", "push", {"rust-build-macos": "cancelled", "rust-test-macos": "skipped", "rust-macos": "skipped"}),
            ("main_macos_test_failed", "push", {"rust-test-macos": "failure", "rust-macos": "skipped"}),
            ("main_macos_skipped_without_release_skip", "push", {"rust-build-macos": "skipped", "rust-test-macos": "skipped", "rust-macos": "skipped"}),
            ("merge_group_macos_skipped", "merge_group", {"rust-build-macos": "skipped", "rust-test-macos": "skipped", "rust-macos": "skipped"}),
        ]
        for label, event_name, overrides in failing:
            with self.subTest(case=label), self.assertRaises(AssertionError):
                self.run_gate(
                    event_name,
                    overrides,
                    changes_result="skipped" if event_name == "merge_group" else "success",
                    changes_outputs={"skip": "false", "apple": "true", "web": "true"},
                )


if __name__ == "__main__":
    unittest.main()
