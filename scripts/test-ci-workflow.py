#!/usr/bin/env python3
"""Verify CI workflow path filters, Apple web-artifact reuse, and CI gate rules."""
import json
import os
from pathlib import Path
import re
import textwrap
import unittest
from unittest.mock import patch

CI_WORKFLOW = Path(__file__).resolve().parents[1] / ".github/workflows/ci.yml"

ALL_GATE_JOBS = (
    "changes",
    "scripts",
    "web",
    "browser-extended",
    "rust-plan",
    "rust-build-linux",
    "rust-build-macos",
    "rust-test-linux",
    "rust-test-macos",
    "rust-linux",
    "rust-macos",
    "apple",
    "postgres-contract",
    "release-check",
)

PR_SKIPPED_MACOS_RUST = {
    "rust-build-macos": "skipped",
    "rust-test-macos": "skipped",
    "rust-macos": "skipped",
}


def extract_job_block(text, job_name):
    match = re.search(
        rf"^  {re.escape(job_name)}:\n(?P<body>(?:^(?:    .*|\s*)\n)*)",
        text,
        re.MULTILINE,
    )
    if not match:
        raise AssertionError(f"job {job_name!r} not found in {CI_WORKFLOW}")
    return match.group("body")


def extract_apple_path_regex(text):
    changes = extract_job_block(text, "changes")
    match = re.search(
        r"if grep -qE '([^']+)' files\.txt; then echo \"apple=true\"; else echo \"apple=false\"; fi",
        changes,
    )
    if not match:
        raise AssertionError("PR apple path filter regex not found in changes job")
    return match.group(1)


def extract_gate_python(text):
    gate = extract_job_block(text, "test")
    match = re.search(r"python3 - <<'PY'\n(?P<code>.*?)\n\s+PY\b", gate, re.DOTALL)
    if not match:
        raise AssertionError("inline Python gate script not found in test job")
    return textwrap.dedent(match.group("code"))


def make_results(overrides=None, *, changes_result="success", changes_outputs=None):
    results = {job: {"result": "success", "outputs": {}} for job in ALL_GATE_JOBS}
    results["changes"] = {
        "result": changes_result,
        "outputs": {} if changes_outputs is None else dict(changes_outputs),
    }
    for job, status in (overrides or {}).items():
        results[job] = {"result": status, "outputs": {}}
    return results


class CiWorkflowTests(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        cls.text = CI_WORKFLOW.read_text(encoding="utf-8")
        cls.apple_pattern = re.compile(extract_apple_path_regex(cls.text))
        cls.gate_code = compile(extract_gate_python(cls.text), str(CI_WORKFLOW), "exec")

    def run_gate(self, event_name, results):
        env = {"EVENT_NAME": event_name, "RESULTS": json.dumps(results)}
        with patch.dict(os.environ, env, clear=False):
            exec(self.gate_code, {})

    def test_pr_apple_path_filter_matches_only_apple_script_and_workflow(self):
        should_match = (
            "apple/SteveClient.xcodeproj/project.pbxproj",
            "apple/Packages/SteveClientKit/Sources/App.swift",
            "scripts/build-apple-client.sh",
            ".github/workflows/ci.yml",
        )
        should_skip = (
            "web/src/App.tsx",
            "web/test/browser-smoke.mjs",
            "package.json",
            "package-lock.json",
            "hub-rs/crates/steve-core/src/lib.rs",
            "docs/releases/0.22.0.md",
            "apple-notes.txt",
            "scripts/build-apple-client.sh.bak",
            ".github/workflows/ci.yml.bak",
        )
        for path in should_match:
            with self.subTest(match=path):
                self.assertIsNotNone(self.apple_pattern.search(path))
        for path in should_skip:
            with self.subTest(skip=path):
                self.assertIsNone(self.apple_pattern.search(path))

    def test_apple_job_reuses_web_dist_without_node_rebuild(self):
        apple = extract_job_block(self.text, "apple")
        self.assertRegex(apple, r"^\s+needs:\s*\[changes,\s*web\]", apple)
        self.assertIn("needs.web.result == 'success'", apple)
        self.assertIn("actions/download-artifact@", apple)
        self.assertIn("name: ci-web-dist", apple)
        self.assertIn("path: web/dist", apple)
        self.assertIn("test -f web/dist/index.html", apple)
        for forbidden in ("actions/setup-node", "npm ci", "npm run build:web"):
            self.assertNotIn(forbidden, apple)
        for target in ("test", "mac", "ios-sim"):
            self.assertIn(f"scripts/build-apple-client.sh {target}", apple)

    def test_gate_allows_skipped_apple_only_on_non_apple_pr_or_release_notes_skip(self):
        # Web-only PR: apple and macOS Rust skipped, web & browser-extended pass -> gate passes.
        self.run_gate(
            "pull_request",
            make_results(
                {**PR_SKIPPED_MACOS_RUST, "apple": "skipped"},
                changes_outputs={"skip": "false", "apple": "false", "web": "true"},
            ),
        )
        # Rust-only PR: apple, macOS Rust, and browser-extended skipped -> gate passes.
        self.run_gate(
            "pull_request",
            make_results(
                {**PR_SKIPPED_MACOS_RUST, "apple": "skipped", "browser-extended": "skipped"},
                changes_outputs={"skip": "false", "apple": "false", "web": "false"},
            ),
        )
        # Apple PR: apple runs and succeeds, macOS Rust skipped -> gate passes.
        self.run_gate(
            "pull_request",
            make_results(
                {**PR_SKIPPED_MACOS_RUST, "browser-extended": "skipped"},
                changes_outputs={"skip": "false", "apple": "true", "web": "false"},
            ),
        )
        # Release-notes-only push: skipped jobs allowed -> gate passes.
        self.run_gate(
            "push",
            make_results(
                {
                    "rust-build-linux": "skipped",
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
            ),
        )
        # merge_group: changes skipped, every other job succeeds -> gate passes.
        self.run_gate("merge_group", make_results(changes_result="skipped"))

    def test_gate_fails_closed_on_missing_required_apple_or_web_failure(self):
        failing_cases = [
            (
                "apple_pr_skipped",
                "pull_request",
                make_results(
                    {**PR_SKIPPED_MACOS_RUST, "apple": "skipped"},
                    changes_outputs={"skip": "false", "apple": "true", "web": "false"},
                ),
            ),
            (
                "apple_pr_cancelled",
                "pull_request",
                make_results(
                    {**PR_SKIPPED_MACOS_RUST, "apple": "cancelled"},
                    changes_outputs={"skip": "false", "apple": "true", "web": "false"},
                ),
            ),
            (
                "non_apple_pr_web_failed",
                "pull_request",
                make_results(
                    {**PR_SKIPPED_MACOS_RUST, "web": "failure", "apple": "skipped", "release-check": "skipped"},
                    changes_outputs={"skip": "false", "apple": "false", "web": "true"},
                ),
            ),
            (
                "non_apple_pr_apple_failed",
                "pull_request",
                make_results(
                    {**PR_SKIPPED_MACOS_RUST, "apple": "failure"},
                    changes_outputs={"skip": "false", "apple": "false", "web": "false"},
                ),
            ),
            (
                "main_push_cannot_skip_apple_even_if_apple_output_false",
                "push",
                make_results(
                    {"apple": "skipped"},
                    changes_outputs={"skip": "false", "apple": "false", "web": "false"},
                ),
            ),
            (
                "main_push_apple_unacquired_cancelled",
                "push",
                make_results(
                    {"apple": "cancelled"},
                    changes_outputs={"skip": "false", "apple": "true", "web": "false"},
                ),
            ),
            (
                "merge_group_apple_skipped",
                "merge_group",
                make_results({"apple": "skipped"}, changes_result="skipped"),
            ),
            (
                "changes_failed",
                "pull_request",
                make_results({**PR_SKIPPED_MACOS_RUST, "apple": "skipped"}, changes_result="failure"),
            ),
        ]
        for name, event_name, results in failing_cases:
            with self.subTest(case=name), self.assertRaises(AssertionError):
                self.run_gate(event_name, results)


if __name__ == "__main__":
    unittest.main()
