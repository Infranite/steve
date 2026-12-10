#!/usr/bin/env python3
"""Verify CI workflow path filters, Apple web-artifact reuse, and CI gate rules."""
import importlib.util
import json
import os
from pathlib import Path
import re
import sys
import textwrap
import unittest
from unittest.mock import patch

CI_WORKFLOW = Path(__file__).resolve().parents[1] / ".github/workflows/ci.yml"
PR_DESCRIPTION_WORKFLOW = Path(__file__).resolve().parents[1] / ".github/workflows/pr-description.yml"
RELEASE_WORKFLOW = Path(__file__).resolve().parents[1] / ".github/workflows/release.yml"
RERUN_WORKFLOW = Path(__file__).resolve().parents[1] / ".github/workflows/ci-rerun.yml"
RELEASE_RERUN_WORKFLOW = Path(__file__).resolve().parents[1] / ".github/workflows/release-rerun.yml"


def load_script_module(name, filename):
    path = Path(__file__).with_name(filename)
    spec = importlib.util.spec_from_file_location(name, path)
    assert spec is not None and spec.loader is not None
    mod = importlib.util.module_from_spec(spec)
    sys.modules[name] = mod
    spec.loader.exec_module(mod)
    return mod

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

PR_SKIPPED_MACOS_RUST = {
    "rust-build-macos": "skipped",
    "rust-test-macos": "skipped",
    "rust-macos": "skipped",
}


def extract_job_block(text, job_name, workflow_path=CI_WORKFLOW):
    match = re.search(
        rf"^  {re.escape(job_name)}:\n(?P<body>(?:^(?:    .*|\s*)\n)*)",
        text,
        re.MULTILINE,
    )
    if not match:
        raise AssertionError(f"job {job_name!r} not found in {workflow_path}")
    return match.group("body")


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
        cls.ci_changes = load_script_module("test_ci_workflow_changes", "ci-changes.py")
        cls.gate_code = compile(extract_gate_python(cls.text), str(CI_WORKFLOW), "exec")

    def run_gate(self, event_name, results):
        env = {"EVENT_NAME": event_name, "RESULTS": json.dumps(results)}
        with patch.dict(os.environ, env, clear=False):
            exec(self.gate_code, {})

    def test_pr_apple_path_filter_matches_only_apple_script_and_workflow(self):
        changes = extract_job_block(self.text, "changes")
        self.assertIn("python3 scripts/ci-changes.py", changes)
        for out_key in ("skip", "rust", "web", "web_dist", "postgres", "release_check", "apple"):
            self.assertIn(f"{out_key}:", changes)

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
                self.assertTrue(self.ci_changes.classify_paths([path], event_name="pull_request").apple)
        for path in should_skip:
            with self.subTest(skip=path):
                self.assertFalse(self.ci_changes.classify_paths([path], event_name="pull_request").apple)

    def test_apple_job_reuses_web_dist_without_node_rebuild(self):
        apple = extract_job_block(self.text, "apple")
        self.assertRegex(apple, r"^\s+needs:\s*\[changes,\s*web-build\]", apple)
        self.assertIn("needs.web-build.result == 'success'", apple)
        self.assertNotIn("needs.web.result", apple)
        self.assertIn("actions/download-artifact@", apple)
        self.assertIn("name: ci-web-dist", apple)
        self.assertIn("path: web/dist", apple)
        self.assertIn("test -f web/dist/index.html", apple)
        for forbidden in ("actions/setup-node", "npm ci", "npm run build:web"):
            self.assertNotIn(forbidden, apple)
        for target in ("test", "mac", "ios-sim"):
            self.assertIn(f"scripts/build-apple-client.sh {target}", apple)

    def test_web_build_split_eliminates_duplicate_tsc_and_unblocks_apple_and_release_check(self):
        root_pkg = json.loads((CI_WORKFLOW.parents[2] / "package.json").read_text(encoding="utf-8"))
        web_pkg = json.loads((CI_WORKFLOW.parents[2] / "web/package.json").read_text(encoding="utf-8"))
        self.assertEqual(web_pkg["scripts"]["build:vite"], "vite build")
        self.assertIn("tsc -p tsconfig.app.json --noEmit", web_pkg["scripts"]["build"])
        self.assertEqual(root_pkg["scripts"]["build:web:vite"], "npm -w web run build:vite")
        self.assertEqual(root_pkg["scripts"]["build:web"], "npm -w web run build")

        web_build = extract_job_block(self.text, "web-build")
        self.assertIn("runs-on: ubuntu-22.04", web_build)
        self.assertIn("npm run build:web:vite", web_build)
        self.assertIn("test -f web/dist/index.html", web_build)
        self.assertIn("name: ci-web-dist", web_build)
        self.assertIn("path: web/dist", web_build)
        for forbidden in ("npm run check", "npm run test:web", "playwright", "npm run build:web\n"):
            self.assertNotIn(forbidden, web_build)

        web = extract_job_block(self.text, "web")
        self.assertIn("npm run check && npm run test:web", web)
        self.assertIn("npm run test:web:browser-smoke", web)
        for forbidden in ("npm run build:web", "ci-web-dist", "actions/upload-artifact@"):
            self.assertNotIn(forbidden, web)

        release_check = extract_job_block(self.text, "release-check")
        self.assertRegex(release_check, r"(?m)^\s+needs:\s*\[changes,\s*web-build\]", release_check)
        self.assertIn("needs.web-build.result == 'success'", release_check)
        self.assertNotIn("needs.web.result", release_check)
        self.assertIn("name: ci-web-dist", release_check)

        release_text = RELEASE_WORKFLOW.read_text(encoding="utf-8")
        release_web = extract_job_block(release_text, "web", RELEASE_WORKFLOW)
        self.assertIn("npm run build:web:vite", release_web)
        for forbidden in ("npm run check", "npm run test:web", "playwright", "npm run build:web\n"):
            self.assertNotIn(forbidden, release_web)

    def test_job_path_gating_expressions_match_skip_matrix(self):
        expected_conditions = {
            "web-build": (
                "needs: changes",
                "needs.changes.outputs.skip != 'true'",
                "(github.event_name != 'pull_request' || needs.changes.outputs.web_dist != 'false')",
            ),
            "web": (
                "needs: changes",
                "needs.changes.outputs.skip != 'true'",
                "(github.event_name != 'pull_request' || needs.changes.outputs.web != 'false')",
            ),
            "browser-extended": (
                "needs: changes",
                "needs.changes.outputs.skip != 'true'",
                "needs.changes.outputs.web != 'false'",
            ),
            "rust-build-linux": (
                "needs: changes",
                "needs.changes.outputs.skip != 'true'",
                "(github.event_name != 'pull_request' || needs.changes.outputs.rust != 'false')",
            ),
            "rust-lint": (
                "needs: changes",
                "needs.changes.outputs.skip != 'true'",
                "(github.event_name != 'pull_request' || needs.changes.outputs.rust != 'false')",
            ),
            "postgres-contract": (
                "needs: changes",
                "needs.changes.outputs.skip != 'true'",
                "(github.event_name != 'pull_request' || needs.changes.outputs.postgres != 'false')",
            ),
            "release-check": (
                "needs: [changes, web-build]",
                "needs.changes.outputs.skip != 'true'",
                "needs.web-build.result == 'success'",
                "(github.event_name != 'pull_request' || needs.changes.outputs.release_check != 'false')",
            ),
            "apple": (
                "needs: [changes, web-build]",
                "needs.web-build.result == 'success'",
                "needs.changes.outputs.skip != 'true'",
                "(github.event_name != 'pull_request' || needs.changes.outputs.apple != 'false')",
            ),
        }
        for job_name, fragments in expected_conditions.items():
            body = extract_job_block(self.text, job_name)
            for fragment in fragments:
                with self.subTest(job=job_name, fragment=fragment):
                    self.assertIn(fragment, body)
        scripts = extract_job_block(self.text, "scripts")
        self.assertNotRegex(scripts, r"(?m)^    if:")
        script_checks = (CI_WORKFLOW.parents[2] / "scripts/ci-script-checks.sh").read_text(encoding="utf-8")
        self.assertIn("python3 scripts/check-read-side-guard.py", script_checks)
        self.assertIn("python3 scripts/test-check-read-side-guard.py", script_checks)
        self.assertIn("python3 scripts/test-ci-changes.py", script_checks)

    def test_gate_allows_skipped_jobs_according_to_path_gating_and_release_notes_skip(self):
        # Pure Web UI PR: skips Rust, postgres, release-check, and apple; web-build, web & browser-extended pass -> gate passes.
        self.run_gate(
            "pull_request",
            make_results(
                {
                    **PR_SKIPPED_MACOS_RUST,
                    "rust-build-linux": "skipped",
                    "rust-lint": "skipped",
                    "rust-test-linux": "skipped",
                    "rust-linux": "skipped",
                    "postgres-contract": "skipped",
                    "release-check": "skipped",
                    "apple": "skipped",
                },
                changes_outputs={
                    "skip": "false",
                    "rust": "false",
                    "web": "true",
                    "web_dist": "true",
                    "postgres": "false",
                    "release_check": "false",
                    "apple": "false",
                },
            ),
        )
        # Docs/scripts-only PR: skips Rust, web-build, web, browser-extended, postgres, release-check, and apple -> gate passes.
        self.run_gate(
            "pull_request",
            make_results(
                {
                    **PR_SKIPPED_MACOS_RUST,
                    "web-build": "skipped",
                    "web": "skipped",
                    "browser-extended": "skipped",
                    "rust-build-linux": "skipped",
                    "rust-lint": "skipped",
                    "rust-test-linux": "skipped",
                    "rust-linux": "skipped",
                    "postgres-contract": "skipped",
                    "release-check": "skipped",
                    "apple": "skipped",
                },
                changes_outputs={
                    "skip": "false",
                    "rust": "false",
                    "web": "false",
                    "web_dist": "false",
                    "postgres": "false",
                    "release_check": "false",
                    "apple": "false",
                },
            ),
        )
        # Non-store Rust PR: skips postgres, apple, web, and browser-extended; web-build builds ci-web-dist for release-check -> gate passes.
        self.run_gate(
            "pull_request",
            make_results(
                {
                    **PR_SKIPPED_MACOS_RUST,
                    "web": "skipped",
                    "browser-extended": "skipped",
                    "postgres-contract": "skipped",
                    "apple": "skipped",
                },
                changes_outputs={
                    "skip": "false",
                    "rust": "true",
                    "web": "false",
                    "web_dist": "true",
                    "postgres": "false",
                    "release_check": "true",
                    "apple": "false",
                },
            ),
        )
        # Store Rust PR: runs Linux Rust, postgres-contract, web-build, and release-check; skips web, browser-extended, and apple -> gate passes.
        self.run_gate(
            "pull_request",
            make_results(
                {
                    **PR_SKIPPED_MACOS_RUST,
                    "web": "skipped",
                    "browser-extended": "skipped",
                    "apple": "skipped",
                },
                changes_outputs={
                    "skip": "false",
                    "rust": "true",
                    "web": "false",
                    "web_dist": "true",
                    "postgres": "true",
                    "release_check": "true",
                    "apple": "false",
                },
            ),
        )
        # Apple-only PR: web-build and apple pass; Rust, postgres, release-check, web, and browser-extended skipped -> gate passes.
        self.run_gate(
            "pull_request",
            make_results(
                {
                    **PR_SKIPPED_MACOS_RUST,
                    "web": "skipped",
                    "browser-extended": "skipped",
                    "rust-build-linux": "skipped",
                    "rust-lint": "skipped",
                    "rust-test-linux": "skipped",
                    "rust-linux": "skipped",
                    "postgres-contract": "skipped",
                    "release-check": "skipped",
                },
                changes_outputs={
                    "skip": "false",
                    "rust": "false",
                    "web": "false",
                    "web_dist": "true",
                    "postgres": "false",
                    "release_check": "false",
                    "apple": "true",
                },
            ),
        )
        # Packaging-only PR: web-build and release-check pass; Rust, postgres, web, browser-extended, and apple skipped -> gate passes.
        self.run_gate(
            "pull_request",
            make_results(
                {
                    **PR_SKIPPED_MACOS_RUST,
                    "web": "skipped",
                    "browser-extended": "skipped",
                    "rust-build-linux": "skipped",
                    "rust-lint": "skipped",
                    "rust-test-linux": "skipped",
                    "rust-linux": "skipped",
                    "postgres-contract": "skipped",
                    "apple": "skipped",
                },
                changes_outputs={
                    "skip": "false",
                    "rust": "false",
                    "web": "false",
                    "web_dist": "true",
                    "postgres": "false",
                    "release_check": "true",
                    "apple": "false",
                },
            ),
        )
        # Release-notes-only PR & push: heavy jobs including `web-build` and `web` skipped -> gate passes.
        for event_name in ("pull_request", "push"):
            self.run_gate(
                event_name,
                make_results(
                    {
                        "web-build": "skipped",
                        "web": "skipped",
                        "browser-extended": "skipped",
                        "rust-build-linux": "skipped",
                        "rust-lint": "skipped",
                        "rust-build-macos": "skipped",
                        "rust-test-linux": "skipped",
                        "rust-test-macos": "skipped",
                        "rust-linux": "skipped",
                        "rust-macos": "skipped",
                        "apple": "skipped",
                        "postgres-contract": "skipped",
                        "release-check": "skipped",
                    },
                    changes_outputs={"skip": "true", "apple": "true", "web": "false", "web_dist": "true"},
                ),
            )
        # Normal main push without web changes: only browser-extended may skip; all other jobs must succeed.
        self.run_gate(
            "push",
            make_results(
                {"browser-extended": "skipped"},
                changes_outputs={
                    "skip": "false",
                    "rust": "true",
                    "web": "false",
                    "web_dist": "true",
                    "postgres": "true",
                    "release_check": "true",
                    "apple": "true",
                },
            ),
        )
        # merge_group: changes skipped, every other job succeeds -> gate passes.
        self.run_gate("merge_group", make_results(changes_result="skipped"))

    def test_gate_fails_closed_on_missing_required_jobs_or_invalid_skips(self):
        failing_cases = [
            (
                "apple_pr_skipped",
                "pull_request",
                make_results(
                    {**PR_SKIPPED_MACOS_RUST, "apple": "skipped"},
                    changes_outputs={"skip": "false", "rust": "true", "web": "false", "web_dist": "true", "postgres": "true", "release_check": "true", "apple": "true"},
                ),
            ),
            (
                "apple_pr_cancelled",
                "pull_request",
                make_results(
                    {**PR_SKIPPED_MACOS_RUST, "apple": "cancelled"},
                    changes_outputs={"skip": "false", "rust": "true", "web": "false", "web_dist": "true", "postgres": "true", "release_check": "true", "apple": "true"},
                ),
            ),
            (
                "rust_pr_skipped_rust_when_rust_true",
                "pull_request",
                make_results(
                    {**PR_SKIPPED_MACOS_RUST, "rust-build-linux": "skipped", "rust-lint": "skipped", "rust-test-linux": "skipped", "rust-linux": "skipped", "apple": "skipped"},
                    changes_outputs={"skip": "false", "rust": "true", "web": "false", "web_dist": "true", "postgres": "true", "release_check": "true", "apple": "false"},
                ),
            ),
            (
                "rust_pr_skipped_rust_lint_when_rust_true",
                "pull_request",
                make_results(
                    {**PR_SKIPPED_MACOS_RUST, "rust-lint": "skipped", "apple": "skipped"},
                    changes_outputs={"skip": "false", "rust": "true", "web": "false", "web_dist": "true", "postgres": "true", "release_check": "true", "apple": "false"},
                ),
            ),
            (
                "rust_pr_lint_failed",
                "pull_request",
                make_results(
                    {**PR_SKIPPED_MACOS_RUST, "rust-lint": "failure", "apple": "skipped"},
                    changes_outputs={"skip": "false", "rust": "true", "web": "false", "web_dist": "true", "postgres": "true", "release_check": "true", "apple": "false"},
                ),
            ),
            (
                "store_pr_skipped_postgres_when_postgres_true",
                "pull_request",
                make_results(
                    {**PR_SKIPPED_MACOS_RUST, "postgres-contract": "skipped", "apple": "skipped"},
                    changes_outputs={"skip": "false", "rust": "true", "web": "false", "web_dist": "true", "postgres": "true", "release_check": "true", "apple": "false"},
                ),
            ),
            (
                "rust_pr_skipped_release_check_when_release_check_true",
                "pull_request",
                make_results(
                    {**PR_SKIPPED_MACOS_RUST, "release-check": "skipped", "apple": "skipped", "web": "skipped", "browser-extended": "skipped"},
                    changes_outputs={"skip": "false", "rust": "true", "web": "false", "web_dist": "true", "postgres": "false", "release_check": "true", "apple": "false"},
                ),
            ),
            (
                "rust_pr_skipped_web_build_when_web_dist_true",
                "pull_request",
                make_results(
                    {**PR_SKIPPED_MACOS_RUST, "web-build": "skipped", "web": "skipped", "browser-extended": "skipped", "release-check": "skipped", "apple": "skipped"},
                    changes_outputs={"skip": "false", "rust": "true", "web": "false", "web_dist": "true", "postgres": "false", "release_check": "true", "apple": "false"},
                ),
            ),
            (
                "web_pr_skipped_web_when_web_true",
                "pull_request",
                make_results(
                    {**PR_SKIPPED_MACOS_RUST, "web": "skipped", "rust-build-linux": "skipped", "rust-lint": "skipped", "rust-test-linux": "skipped", "rust-linux": "skipped", "postgres-contract": "skipped", "release-check": "skipped", "apple": "skipped"},
                    changes_outputs={"skip": "false", "rust": "false", "web": "true", "web_dist": "true", "postgres": "false", "release_check": "false", "apple": "false"},
                ),
            ),
            (
                "web_pr_skipped_browser_extended_when_web_true",
                "pull_request",
                make_results(
                    {**PR_SKIPPED_MACOS_RUST, "browser-extended": "skipped", "rust-build-linux": "skipped", "rust-lint": "skipped", "rust-test-linux": "skipped", "rust-linux": "skipped", "postgres-contract": "skipped", "release-check": "skipped", "apple": "skipped"},
                    changes_outputs={"skip": "false", "rust": "false", "web": "true", "web_dist": "true", "postgres": "false", "release_check": "false", "apple": "false"},
                ),
            ),
            (
                "non_apple_pr_web_failed",
                "pull_request",
                make_results(
                    {**PR_SKIPPED_MACOS_RUST, "web": "failure", "apple": "skipped", "release-check": "skipped"},
                    changes_outputs={"skip": "false", "rust": "false", "web": "true", "web_dist": "true", "postgres": "false", "release_check": "false", "apple": "false"},
                ),
            ),
            (
                "non_apple_pr_web_build_failed",
                "pull_request",
                make_results(
                    {**PR_SKIPPED_MACOS_RUST, "web-build": "failure", "apple": "skipped", "release-check": "skipped"},
                    changes_outputs={"skip": "false", "rust": "false", "web": "true", "web_dist": "true", "postgres": "false", "release_check": "false", "apple": "false"},
                ),
            ),
            (
                "non_apple_pr_apple_failed",
                "pull_request",
                make_results(
                    {**PR_SKIPPED_MACOS_RUST, "apple": "failure"},
                    changes_outputs={"skip": "false", "rust": "true", "web": "false", "web_dist": "true", "postgres": "true", "release_check": "true", "apple": "false"},
                ),
            ),
            (
                "main_push_cannot_skip_rust_when_skip_false",
                "push",
                make_results(
                    {"rust-build-linux": "skipped", "rust-lint": "skipped", "rust-test-linux": "skipped", "rust-linux": "skipped"},
                    changes_outputs={"skip": "false", "rust": "false", "web": "false", "web_dist": "false", "postgres": "false", "release_check": "false", "apple": "false"},
                ),
            ),
            (
                "main_push_cannot_skip_rust_lint_when_skip_false",
                "push",
                make_results(
                    {"rust-lint": "skipped"},
                    changes_outputs={"skip": "false", "rust": "false", "web": "false", "web_dist": "false", "postgres": "false", "release_check": "false", "apple": "false"},
                ),
            ),
            (
                "main_push_cannot_skip_web_when_skip_false",
                "push",
                make_results(
                    {"web": "skipped"},
                    changes_outputs={"skip": "false", "rust": "true", "web": "false", "web_dist": "false", "postgres": "true", "release_check": "true", "apple": "true"},
                ),
            ),
            (
                "main_push_cannot_skip_web_build_when_skip_false",
                "push",
                make_results(
                    {"web-build": "skipped"},
                    changes_outputs={"skip": "false", "rust": "true", "web": "false", "web_dist": "false", "postgres": "true", "release_check": "true", "apple": "true"},
                ),
            ),
            (
                "main_push_cannot_skip_postgres_when_skip_false",
                "push",
                make_results(
                    {"postgres-contract": "skipped"},
                    changes_outputs={"skip": "false", "rust": "true", "web": "false", "web_dist": "true", "postgres": "false", "release_check": "true", "apple": "true"},
                ),
            ),
            (
                "main_push_cannot_skip_release_check_when_skip_false",
                "push",
                make_results(
                    {"release-check": "skipped"},
                    changes_outputs={"skip": "false", "rust": "true", "web": "false", "web_dist": "true", "postgres": "true", "release_check": "false", "apple": "true"},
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
                "merge_group_web_build_skipped",
                "merge_group",
                make_results({"web-build": "skipped"}, changes_result="skipped"),
            ),
            (
                "merge_group_web_skipped",
                "merge_group",
                make_results({"web": "skipped"}, changes_result="skipped"),
            ),
            (
                "merge_group_rust_lint_skipped",
                "merge_group",
                make_results({"rust-lint": "skipped"}, changes_result="skipped"),
            ),
            (
                "changes_failed",
                "pull_request",
                make_results({**PR_SKIPPED_MACOS_RUST, "apple": "skipped"}, changes_result="failure"),
            ),
            (
                "changes_skipped_on_pr",
                "pull_request",
                make_results({**PR_SKIPPED_MACOS_RUST}, changes_result="skipped"),
            ),
        ]
        for name, event_name, results in failing_cases:
            with self.subTest(case=name), self.assertRaises(AssertionError):
                self.run_gate(event_name, results)

    def test_ci_self_hosted_macos_runner_routing_and_security_guards(self):
        watchdog_mod = load_script_module("test_ci_workflow_wd", "macos-runner-watchdog.py")
        rerun_mod = load_script_module("test_ci_workflow_rerun", "rerun-unacquired.py")
        select_mod = load_script_module("test_ci_workflow_sel", "select-macos-runner.py")
        self.assertEqual(select_mod.DEFAULT_SELF_HOSTED_LABELS, ("self-hosted", "macOS", "ARM64"))

        plan = extract_job_block(self.text, "rust-plan")
        self.assertIn("scripts/select-macos-runner.py --mode ci --allowed-ref refs/heads/main", plan)
        self.assertIn("actions: read", plan)
        self.assertIn("GITHUB_TOKEN: ${{ github.token }}", plan)
        for key in ("macos_runs_on", "macos_self_hosted", "macos_shard_count", "macos_shards"):
            self.assertIn(f"{key}:", plan)
        for var in ("MACOS_RUNNER_STATUS", "MACOS_RUNNER_DISABLED", "MACOS_RUNNER_LABELS"):
            self.assertIn(f"vars.{var}", plan)

        watchdog = extract_job_block(self.text, "macos-watchdog")
        self.assertIn("github.event_name == 'push' && github.ref == 'refs/heads/main'", watchdog)
        self.assertIn("needs.rust-plan.outputs.macos_self_hosted == 'true'", watchdog)
        self.assertIn("runs-on: ubuntu-22.04", watchdog)
        self.assertIn("actions: write", watchdog)
        self.assertIn("scripts/macos-runner-watchdog.py", watchdog)
        self.assertIn('--stage "rust-build (macos-15)"', watchdog)
        self.assertIn('--stage "rust-test (macos-15,"', watchdog)
        self._assert_watchdog_timeout_exceeds_max_runtime(watchdog, watchdog_mod.WATCHDOG_MAX_RUNTIME_SECONDS, "ci.yml")

        for job_name in ("rust-build-macos", "rust-test-macos"):
            body = extract_job_block(self.text, job_name)
            self.assertIn(
                "runs-on: ${{ (github.event_name == 'push' && github.ref == 'refs/heads/main') "
                "&& fromJSON(needs.rust-plan.outputs.macos_runs_on) || 'macos-15' }}",
                body,
            )
            self.assertIn(f"name: {rerun_mod.PRUNE_STEP_NAME}", body)
            self.assertIn("scripts/prune-self-hosted-cache.py", body)

        build_macos = extract_job_block(self.text, "rust-build-macos")
        self.assertIn('touch "$RUNNER_WORKSPACE/cargo-target-ci"', build_macos)
        self.assertIn('CARGO_TARGET_DIR=$RUNNER_WORKSPACE/cargo-target-ci', build_macos)
        self.assertIn('${CARGO_TARGET_DIR:-hub-rs/target}/cargo-timings/cargo-timing.html', build_macos)

        verify_macos = extract_job_block(self.text, "rust-macos")
        self.assertIn("SHARDS: ${{ needs.rust-plan.outputs.macos_shard_count }}", verify_macos)

        # Apple builds require full Xcode and must stay on GitHub-hosted macos-15.
        apple = extract_job_block(self.text, "apple")
        self.assertIn("runs-on: macos-15", apple)
        self.assertNotIn("macos_runs_on", apple)

        # CI gate must not depend on macos-watchdog (a transient watchdog API hiccup must not fail a green run).
        gate = extract_job_block(self.text, "test")
        self.assertNotIn("macos-watchdog", gate)

    def test_self_hosted_macos_uses_local_python_and_runner_tool_cache_for_node(self):
        script_checks = (CI_WORKFLOW.parents[2] / "scripts/ci-script-checks.sh").read_text(encoding="utf-8")
        self.assertIn("python3 scripts/test-setup-self-hosted-python.py", script_checks)

        release_text = RELEASE_WORKFLOW.read_text(encoding="utf-8")
        cases = (
            ("ci.yml", self.text, "rust-build-macos", CI_WORKFLOW,
             "needs.rust-plan.outputs.macos_self_hosted != 'true'",
             "needs.rust-plan.outputs.macos_self_hosted == 'true'"),
            ("ci.yml", self.text, "rust-test-macos", CI_WORKFLOW,
             "needs.rust-plan.outputs.macos_self_hosted != 'true'",
             "needs.rust-plan.outputs.macos_self_hosted == 'true'"),
            ("release.yml", release_text, "build", RELEASE_WORKFLOW,
             "!matrix.self_hosted",
             "matrix.self_hosted"),
        )
        for wf_label, wf_text, job_name, wf_path, hosted_cond, self_hosted_cond in cases:
            with self.subTest(workflow=wf_label, job=job_name):
                body = extract_job_block(wf_text, job_name, wf_path)
                # `actions/setup-python@v5` hardcodes `/Users/runner/hostedtoolcache` and runs `sudo installer`
                # on macOS, so every self-hosted-capable job must skip it on self-hosted macOS and invoke
                # `scripts/setup-self-hosted-python.sh` instead.
                self.assertRegex(
                    body,
                    rf"(?m)^      - uses: actions/setup-python@[0-9a-f]+ # v5\n"
                    rf"        if: \$\{{\{{ {re.escape(hosted_cond)} \}}\}}\n"
                    rf"        with:\n"
                    rf"          python-version: '3\.13'$",
                    f"{wf_label} `{job_name}` must skip actions/setup-python on self-hosted macOS",
                )
                self.assertRegex(
                    body,
                    rf"(?m)^      - name: Select local Python 3\.13\+ on self-hosted macOS runner\n"
                    rf"        if: \$\{{\{{ {re.escape(self_hosted_cond)} \}}\}}\n"
                    rf"        run: sh scripts/setup-self-hosted-python\.sh$",
                    f"{wf_label} `{job_name}` must select verified local Python 3.13+ on self-hosted macOS",
                )

        # `rust-test-macos` runs `actions/setup-node`, which extracts tarballs without sudo into
        # `RUNNER_TOOL_CACHE`; pin both toolcache env vars to `${{ runner.tool_cache }}`.
        test_macos = extract_job_block(self.text, "rust-test-macos")
        self.assertRegex(
            test_macos,
            r"(?m)^      - uses: actions/setup-node@[0-9a-f]+ # v4\n"
            r"        env:\n"
            r"          RUNNER_TOOL_CACHE: \$\{\{ runner\.tool_cache \}\}\n"
            r"          AGENT_TOOLSDIRECTORY: \$\{\{ runner\.tool_cache \}\}\n"
            r"        with:\n"
            r"          node-version: '24'$",
        )

        # `rust-macos` runs on Ubuntu and `apple` stays on hosted `macos-15`; neither runs on self-hosted macOS.
        self.assertIn("runs-on: ubuntu-22.04", extract_job_block(self.text, "rust-macos"))
        apple = extract_job_block(self.text, "apple")
        self.assertIn("runs-on: macos-15", apple)
        self.assertNotIn("actions/setup-python", apple)
        self.assertNotIn("actions/setup-node", apple)

    def _assert_watchdog_timeout_exceeds_max_runtime(self, watchdog_body, default_max_runtime_s, label):
        timeout_match = re.search(r"^\s+timeout-minutes:\s*(\d+)\b", watchdog_body, re.MULTILINE)
        self.assertIsNotNone(timeout_match, f"timeout-minutes missing in {label} macos-watchdog")
        timeout_s = int(timeout_match.group(1)) * 60
        max_rt_match = re.search(r"--max-runtime\s+(\d+)\b", watchdog_body)
        max_runtime_s = int(max_rt_match.group(1)) if max_rt_match else int(default_max_runtime_s)
        self.assertGreater(
            timeout_s,
            max_runtime_s,
            f"{label} macos-watchdog timeout ({timeout_s}s) must strictly exceed --max-runtime ({max_runtime_s}s)",
        )

    def test_release_workflow_self_hosted_macos_routing_and_hosted_publish(self):
        watchdog_mod = load_script_module("test_rel_workflow_wd", "macos-runner-watchdog.py")
        rerun_mod = load_script_module("test_rel_workflow_rerun", "rerun-unacquired.py")
        release_text = RELEASE_WORKFLOW.read_text(encoding="utf-8")
        plan = extract_job_block(release_text, "plan", RELEASE_WORKFLOW)
        self.assertIn("scripts/select-macos-runner.py --mode release --allowed-ref-prefix refs/tags/v", plan)
        self.assertIn("actions: read", plan)
        self.assertIn("GITHUB_TOKEN: ${{ github.token }}", plan)
        self.assertIn("release_matrix:", plan)

        watchdog = extract_job_block(release_text, "macos-watchdog", RELEASE_WORKFLOW)
        self.assertRegex(watchdog, r"(?m)^\s+needs:\s*\[plan,\s*web\]", watchdog)
        self.assertIn("needs.plan.outputs.macos_self_hosted == 'true'", watchdog)
        self.assertIn("needs.web.result == 'success'", watchdog)
        self.assertIn("runs-on: ubuntu-22.04", watchdog)
        self.assertIn("actions: write", watchdog)
        self.assertIn('--stage "build (aarch64-apple-darwin)"', watchdog)
        self.assertNotIn('--stage "package (aarch64-apple-darwin)"', watchdog)
        self._assert_watchdog_timeout_exceeds_max_runtime(watchdog, watchdog_mod.WATCHDOG_MAX_RUNTIME_SECONDS, "release.yml")

        # Release web job only bundles `web/dist`; CI already ran type checks and tests on this exact SHA.
        web = extract_job_block(release_text, "web", RELEASE_WORKFLOW)
        self.assertIn("npm run build:web:vite", web)
        self.assertIn("name: release-web", web)
        self.assertIn("path: web/dist", web)
        for forbidden in ("npm run check", "npm run test:web", "playwright"):
            self.assertNotIn(forbidden, web)

        # Packaging and verification run in-place inside `build` so macOS only acquires one runner per release.
        self.assertNotRegex(release_text, r"(?m)^  package:")
        self.assertNotIn("binaries-", release_text)
        self.assertNotIn("release-binaries.tar", release_text)

        build = extract_job_block(release_text, "build", RELEASE_WORKFLOW)
        self.assertIn("name: build (${{ matrix.target }})", build)
        self.assertRegex(build, r"(?m)^\s+needs:\s*\[plan,\s*web\]", build)
        self.assertIn("fromJSON(needs.plan.outputs.release_matrix)", build)
        self.assertIn(
            "runs-on: ${{ (github.event_name == 'push' && startsWith(github.ref, 'refs/tags/v')) "
            "&& matrix.runner || (matrix.target == 'aarch64-apple-darwin' && 'macos-15' || 'ubuntu-22.04') }}",
            build,
        )
        self.assertIn('touch "$RUNNER_WORKSPACE/cargo-target-release"', build)
        self.assertIn("CARGO_TARGET_DIR=$RUNNER_WORKSPACE/cargo-target-release", build)
        self.assertIn("cargo clean --locked --manifest-path hub-rs/Cargo.toml --workspace --profile release", build)
        self.assertIn("${CARGO_TARGET_DIR:-hub-rs/target}/release", build)
        self.assertRegex(
            build,
            r"(?m)^      - name: Boundary, migration lock and release script checks\n"
            r"        if: runner\.os == 'Linux'\n"
            r"        env:\n"
            r"          STEVE_PUBLIC_BOUNDARY_PATTERNS: \$\{\{ secrets\.STEVE_PUBLIC_BOUNDARY_PATTERNS \}\}\n"
            r"        run: sh scripts/ci-script-checks\.sh \"\$GITHUB_REF_NAME\"$",
        )
        self.assertIn(
            'python3 ops/test-release-identity.py "${CARGO_TARGET_DIR:-hub-rs/target}/release/steve-hub"',
            build,
        )
        self.assertIn('python3 scripts/package-release.py restic --target "$TARGET" --out release-restic', build)
        self.assertIn("name: release-web", build)
        self.assertIn("python3 scripts/package-release.py package", build)
        self.assertIn("--restic-dir release-restic", build)
        self.assertIn("python3 scripts/package-release.py verify", build)
        self.assertIn("name: bundle-${{ matrix.target }}", build)
        self.assertIn(f"name: {rerun_mod.PRUNE_STEP_NAME}", build)
        self.assertIn("scripts/prune-self-hosted-cache.py", build)

        # Release attestation uses `--deny-self-hosted-runners`, so `publish` must stay on hosted Ubuntu.
        publish = extract_job_block(release_text, "publish", RELEASE_WORKFLOW)
        self.assertRegex(publish, r"(?m)^\s+needs:\s*build$", publish)
        self.assertIn("runs-on: ubuntu-24.04", publish)
        self.assertIn("pattern: bundle-*", publish)
        self.assertIn("actions/attest-build-provenance@", publish)
        self.assertIn("--deny-self-hosted-runners", publish)

    def test_ci_and_release_rerun_workflows_are_split_and_cover_failures_and_cancellations(self):
        ci_rerun_text = RERUN_WORKFLOW.read_text(encoding="utf-8")
        self.assertIn("workflows: [CI]", ci_rerun_text)
        self.assertIn("branches: [main]", ci_rerun_text)
        ci_rerun_job = extract_job_block(ci_rerun_text, "rerun", RERUN_WORKFLOW)
        self.assertIn("github.event.workflow_run.event == 'push'", ci_rerun_job)
        self.assertIn("github.event.workflow_run.head_branch == 'main'", ci_rerun_job)
        self.assertIn("github.event.workflow_run.conclusion == 'failure'", ci_rerun_job)
        self.assertIn("github.event.workflow_run.conclusion == 'cancelled'", ci_rerun_job)
        self.assertIn('scripts/rerun-unacquired.py "$RUN_ID" "$ATTEMPT"', ci_rerun_job)

        rel_rerun_text = RELEASE_RERUN_WORKFLOW.read_text(encoding="utf-8")
        self.assertIn("workflows: [Release]", rel_rerun_text)
        self.assertNotIn("branches: [main]", rel_rerun_text)
        rel_rerun_job = extract_job_block(rel_rerun_text, "rerun", RELEASE_RERUN_WORKFLOW)
        self.assertIn("github.event.workflow_run.event == 'push'", rel_rerun_job)
        self.assertIn("startsWith(github.event.workflow_run.head_branch, 'v')", rel_rerun_job)
        self.assertIn("github.event.workflow_run.conclusion == 'failure'", rel_rerun_job)
        self.assertIn("github.event.workflow_run.conclusion == 'cancelled'", rel_rerun_job)
        self.assertIn('scripts/rerun-unacquired.py "$RUN_ID" "$ATTEMPT"', rel_rerun_job)

    def test_rust_and_playwright_cache_keys_sharing_and_single_writer_rules(self):
        self.assertRegex(self.text, r"(?m)^  RUST_CACHE_VERSION:\s*'v\d+'")

        linux_key = (
            "key: rust-deps-${{ env.RUST_CACHE_VERSION }}-ubuntu-22.04-${{ runner.arch }}-1.99.1-"
            "${{ hashFiles('hub-rs/Cargo.lock', 'hub-rs/Cargo.toml', 'hub-rs/crates/*/Cargo.toml') }}"
        )
        linux_restore = "restore-keys: rust-deps-${{ env.RUST_CACHE_VERSION }}-ubuntu-22.04-${{ runner.arch }}-1.99.1-"
        clippy_key = (
            "key: rust-clippy-${{ env.RUST_CACHE_VERSION }}-ubuntu-22.04-${{ runner.arch }}-1.99.1-"
            "${{ hashFiles('hub-rs/Cargo.lock', 'hub-rs/Cargo.toml', 'hub-rs/crates/*/Cargo.toml') }}"
        )
        clippy_restore = "restore-keys: rust-clippy-${{ env.RUST_CACHE_VERSION }}-ubuntu-22.04-${{ runner.arch }}-1.99.1-"
        macos_key = (
            "key: rust-deps-${{ env.RUST_CACHE_VERSION }}-macos-15-${{ runner.arch }}-1.99.1-"
            "${{ hashFiles('hub-rs/Cargo.lock', 'hub-rs/Cargo.toml', 'hub-rs/crates/*/Cargo.toml') }}"
        )
        macos_restore = "restore-keys: rust-deps-${{ env.RUST_CACHE_VERSION }}-macos-15-${{ runner.arch }}-1.99.1-"

        # No Rust cache key may hash `.github/workflows/ci.yml` or maintain a separate `rust-release-check` cache.
        self.assertNotIn("'.github/workflows/ci.yml'", self.text)
        self.assertNotIn("rust-release-check-", self.text)

        # Single writers on main: rust-build-linux, rust-lint, and rust-build-macos, all with unconditional restore-keys.
        for job_name, expected_key, expected_restore in (
            ("rust-build-linux", linux_key, linux_restore),
            ("rust-lint", clippy_key, clippy_restore),
            ("rust-build-macos", macos_key, macos_restore),
        ):
            body = extract_job_block(self.text, job_name)
            self.assertIn(expected_key, body)
            self.assertIn(expected_restore, body)
            self.assertEqual(
                body.count("cargo clean --locked --manifest-path hub-rs/Cargo.toml --workspace --profile dev"),
                2,
                f"{job_name} must clean workspace crates both after restore and before saving cache",
            )
            self.assertIn("actions/cache/save@", body)

        # Self-hosted macOS runs use a persistent target dir and must never upload/restore GitHub caches.
        for mac_job in ("rust-build-macos", "rust-test-macos"):
            body = extract_job_block(self.text, mac_job)
            cache_steps = re.findall(
                r"(?m)^      - (?:name: .*\n        )?uses: actions/cache/(?:restore|save)@.*(?:\n(?:        .*|\s*))*",
                body,
            )
            self.assertTrue(cache_steps, f"expected hosted cache steps in {mac_job}")
            for step in cache_steps:
                self.assertIn(
                    "needs.rust-plan.outputs.macos_self_hosted != 'true'",
                    step,
                    f"cache step in {mac_job} must be skipped on self-hosted macOS:\n{step}",
                )

        # Read-only Linux consumers: release-check and postgres-contract reuse the exact same Linux cache key
        # and matching `CARGO_PROFILE_DEV_DEBUG` / `CARGO_PROFILE_DEV_STRIP` profile env vars.
        rust_build_linux = extract_job_block(self.text, "rust-build-linux")
        self.assertIn("CARGO_PROFILE_DEV_DEBUG: '0'", rust_build_linux)
        self.assertIn("CARGO_PROFILE_TEST_DEBUG: '0'", rust_build_linux)
        self.assertIn("CARGO_PROFILE_DEV_STRIP: 'symbols'", rust_build_linux)
        self.assertIn("CARGO_PROFILE_TEST_STRIP: 'symbols'", rust_build_linux)
        for build_job, test_job in (
            ("rust-build-linux", "rust-test-linux"),
            ("rust-build-macos", "rust-test-macos"),
        ):
            build_body = extract_job_block(self.text, build_job)
            test_body = extract_job_block(self.text, test_job)
            self.assertIn("--summarize-full ci-build-artifacts/full.json", build_body)
            self.assertIn(f"needs.{build_job}.outputs.total_tests", test_body)
            self.assertIn(f"needs.{build_job}.outputs.selected_tests", test_body)
            self.assertEqual(test_body.count("--check-shard ci-artifacts/list.json"), 2)
            self.assertIn("--junit ci-artifacts/junit.xml", test_body)
        for job_name in ("release-check", "postgres-contract"):
            body = extract_job_block(self.text, job_name)
            self.assertIn("toolchain: 1.99.1", body)
            self.assertIn("CARGO_PROFILE_DEV_DEBUG: '0'", body)
            self.assertIn("CARGO_PROFILE_DEV_STRIP: 'symbols'", body)
            self.assertIn(linux_key, body)
            self.assertIn(linux_restore, body)
            self.assertIn("cargo clean --locked --manifest-path hub-rs/Cargo.toml --workspace --profile dev", body)
            self.assertNotIn("actions/cache/save@", body, f"{job_name} must be a read-only cache consumer")

        # Playwright Chromium shell cache: keyed by exact installed Playwright version, single writer in `web`.
        pw_key = "key: playwright-v1-${{ runner.os }}-${{ runner.arch }}-${{ steps.playwright-version.outputs.version }}"
        web = extract_job_block(self.text, "web")
        self.assertIn("path: ~/.cache/ms-playwright", web)
        self.assertIn(pw_key, web)
        self.assertIn("if: ${{ steps.playwright-cache.outputs.cache-hit != 'true' }}", web)
        self.assertIn("actions/cache/save@", web)
        self.assertIn("steps.install-playwright.outcome == 'success'", web)

        extended = extract_job_block(self.text, "browser-extended")
        self.assertIn("path: ~/.cache/ms-playwright", extended)
        self.assertIn(pw_key, extended)
        self.assertIn("if: ${{ steps.playwright-cache.outputs.cache-hit != 'true' }}", extended)
        self.assertNotIn("actions/cache/save@", extended)

    def test_hosted_macos_disk_headroom_and_archive_cleanup(self):
        script_checks = (CI_WORKFLOW.parents[2] / "scripts/ci-script-checks.sh").read_text(encoding="utf-8")
        self.assertIn("python3 scripts/test-free-hosted-macos-disk.py", script_checks)

        # Hosted macOS disk cleanup runs ONLY in `rust-build-macos` and `rust-test-macos`,
        # strictly gated off self-hosted runners, and never in `apple` (which needs Xcode/simulators)
        # or Linux Rust jobs.
        for mac_job in ("rust-build-macos", "rust-test-macos"):
            body = extract_job_block(self.text, mac_job)
            self.assertRegex(
                body,
                r"(?m)^      - name: Free unused disk space on hosted macOS runner\n"
                r"        if: \$\{\{ needs\.rust-plan\.outputs\.macos_self_hosted != 'true' \}\}\n"
                r"        run: python3 scripts/free-hosted-macos-disk\.py$",
                f"{mac_job} must reclaim hosted macOS disk space and skip on self-hosted runners",
            )
        for non_cleanup_job in ("apple", "rust-build-linux", "rust-lint", "rust-test-linux"):
            self.assertNotIn(
                "scripts/free-hosted-macos-disk.py",
                extract_job_block(self.text, non_cleanup_job),
                f"{non_cleanup_job} must not run hosted macOS disk cleanup",
            )

        # macOS matches Linux `debug = 0` + `strip = symbols` to shrink target/ and test binaries.
        build_macos = extract_job_block(self.text, "rust-build-macos")
        self.assertIn("CARGO_PROFILE_DEV_DEBUG: '0'", build_macos)
        self.assertIn("CARGO_PROFILE_TEST_DEBUG: '0'", build_macos)
        self.assertIn("CARGO_PROFILE_DEV_STRIP: 'symbols'", build_macos)
        self.assertIn("CARGO_PROFILE_TEST_STRIP: 'symbols'", build_macos)

        # Archive and repack temp live in runner.temp, workspace binaries are cleaned BEFORE repack on
        # hosted macOS, df -h is logged around archive/repack, and the archive is deleted before cache save.
        self.assertIn("ARCHIVE_FILE: ${{ runner.temp }}/rust-test-archive.tar.zst", build_macos)
        self.assertIn("path: ${{ runner.temp }}/rust-test-archive.tar.zst", build_macos)
        self.assertGreaterEqual(build_macos.count('df -h . "${RUNNER_TEMP:-/tmp}"'), 4)

        archive_pos = build_macos.index("cargo nextest archive")
        doctest_pos = build_macos.index("cargo test --locked --manifest-path hub-rs/Cargo.toml --workspace --doc")
        clean_before_repack_pos = build_macos.index("- name: Keep only dependency artifacts before repacking and caching")
        repack_pos = build_macos.index('python3 scripts/slim-nextest-archive.py repack "$ARCHIVE_FILE"')
        upload_pos = build_macos.index("- name: Upload compiled Rust test archive")
        stage_pos = build_macos.index("- name: Stage compiled Rust test archive locally on self-hosted runner")
        rm_archive_pos = build_macos.index("- name: Remove uploaded test archive before saving cache")
        cache_save_pos = build_macos.index("uses: actions/cache/save@", upload_pos)

        self.assertLess(archive_pos, doctest_pos)
        self.assertLess(doctest_pos, clean_before_repack_pos)
        self.assertLess(clean_before_repack_pos, repack_pos)
        self.assertLess(repack_pos, upload_pos)
        self.assertLess(upload_pos, stage_pos)
        self.assertLess(stage_pos, rm_archive_pos)
        self.assertLess(rm_archive_pos, cache_save_pos)

        # Even if doctests fail after rust-build succeeds, workspace artifacts must still be cleaned
        # before actions/cache/save runs.
        clean_step = build_macos[clean_before_repack_pos:repack_pos]
        self.assertIn("!cancelled()", clean_step)
        self.assertIn("needs.rust-plan.outputs.macos_self_hosted != 'true'", clean_step)
        self.assertIn("steps.rust-build.outcome == 'success'", clean_step)

        repack_step = build_macos[build_macos.index("- name: Repack Rust test archive with long-distance zstd"):upload_pos]
        self.assertIn("if: ${{ needs.rust-plan.outputs.macos_self_hosted != 'true' }}", repack_step)
        upload_step = build_macos[upload_pos:stage_pos]
        self.assertIn("if: ${{ needs.rust-plan.outputs.macos_self_hosted != 'true' }}", upload_step)
        stage_step = build_macos[stage_pos:rm_archive_pos]
        self.assertIn("if: ${{ needs.rust-plan.outputs.macos_self_hosted == 'true' }}", stage_step)

        rm_step = build_macos[rm_archive_pos:cache_save_pos]
        self.assertIn("if: ${{ always() }}", rm_step)
        self.assertIn('rm -f "$ARCHIVE_FILE"', rm_step)

    def test_self_hosted_local_archive_handoff_and_structured_fallback(self):
        repo_root = CI_WORKFLOW.parents[2]
        rerun_mod = load_script_module("test_ci_workflow_local_archive_rerun", "rerun-unacquired.py")
        build_macos = extract_job_block(self.text, "rust-build-macos")
        test_macos = extract_job_block(self.text, "rust-test-macos")

        self.assertIn("python3 scripts/self-hosted-local-archive.py stage", build_macos)
        self.assertIn('--workspace "$RUNNER_WORKSPACE"', build_macos)
        self.assertIn('python3 scripts/prune-self-hosted-cache.py --keep-local-archive "run-${RUN_ID}-${RUN_ATTEMPT}.tar.zst"', build_macos)

        dl_pos = test_macos.index("- name: Download compiled Rust test archive")
        locate_pos = test_macos.index("- name: Locate local compiled Rust test archive on self-hosted runner")
        require_step_header = f"- name: {rerun_mod.REQUIRE_LOCAL_ARCHIVE_STEP_NAME}"
        require_pos = test_macos.index(require_step_header)
        extract_pos = test_macos.index("- name: Extract archive and record shard test list")
        self.assertLess(dl_pos, locate_pos)
        self.assertLess(locate_pos, require_pos)
        self.assertLess(require_pos, extract_pos)

        dl_step = test_macos[dl_pos:locate_pos]
        self.assertIn("if: ${{ needs.rust-plan.outputs.macos_self_hosted != 'true' }}", dl_step)
        locate_step = test_macos[locate_pos:require_pos]
        self.assertIn("id: locate-local-archive", locate_step)
        self.assertIn("if: ${{ needs.rust-plan.outputs.macos_self_hosted == 'true' }}", locate_step)
        self.assertIn("python3 scripts/self-hosted-local-archive.py locate", locate_step)
        self.assertIn('--github-env "$GITHUB_ENV"', locate_step)
        self.assertIn('--github-output "$GITHUB_OUTPUT"', locate_step)

        require_step = test_macos[require_pos:extract_pos]
        self.assertIn("id: require-local-archive", require_step)
        self.assertIn(
            "if: ${{ needs.rust-plan.outputs.macos_self_hosted == 'true' && steps.locate-local-archive.outputs.status == 'missing' }}",
            require_step,
        )
        self.assertIn("exit 1", require_step)

        extract_step = test_macos[extract_pos:test_macos.index("- name: Restore cached restic archives")]
        self.assertIn('if [ "${SELF_HOSTED:-}" = "true" ] && [ "${SHARDS:-1}" != "1" ]; then', extract_step)
        self.assertIn('slim-nextest-archive.py extract "${ARCHIVE_FILE:-rust-test-archive.tar.zst}" --to hub-rs', extract_step)

        prune_step = test_macos[test_macos.index(f"- name: {rerun_mod.PRUNE_STEP_NAME}"):]
        self.assertIn('prune-self-hosted-cache.py --remove-local-archive "run-${RUN_ID}-${RUN_ATTEMPT}.tar.zst"', prune_step)
        self.assertIn('prune-self-hosted-cache.py --keep-local-archive "run-${RUN_ID}-${RUN_ATTEMPT}.tar.zst"', prune_step)

        for linux_job in ("rust-build-linux", "rust-lint", "rust-test-linux"):
            linux_body = extract_job_block(self.text, linux_job)
            self.assertNotIn("self-hosted-local-archive.py", linux_body)
            self.assertNotIn("--keep-local-archive", linux_body)
            self.assertNotIn("--remove-local-archive", linux_body)

        local_archive_py = (repo_root / "scripts/self-hosted-local-archive.py").read_text(encoding="utf-8")
        rerun_py = (repo_root / "scripts/rerun-unacquired.py").read_text(encoding="utf-8")
        ci_rerun_yml = (CI_WORKFLOW.parent / "ci-rerun.yml").read_text(encoding="utf-8")
        contributing_md = (repo_root / "CONTRIBUTING.md").read_text(encoding="utf-8")
        script_checks = (repo_root / "scripts/ci-script-checks.sh").read_text(encoding="utf-8")

        for rel, content in (
            ("scripts/self-hosted-local-archive.py", local_archive_py),
            ("scripts/rerun-unacquired.py", rerun_py),
            (".github/workflows/ci.yml", self.text),
            (".github/workflows/ci-rerun.yml", ci_rerun_yml),
            ("CONTRIBUTING.md", contributing_md),
        ):
            self.assertNotIn(
                "STEVE_SELF_HOSTED_LOCAL_ARCHIVE_MISSING",
                content,
                f"{rel} must not use text annotation marker fallback",
            )
        self.assertIn("REQUIRE_LOCAL_ARCHIVE_STEP_NAME", rerun_py)
        self.assertIn(rerun_mod.REQUIRE_LOCAL_ARCHIVE_STEP_NAME, ci_rerun_yml)
        self.assertIn("python3 scripts/test-self-hosted-local-archive.py", script_checks)

    def test_all_rust_toolchain_jobs_use_composite_action_and_self_hosted_local_selection(self):
        repo_root = CI_WORKFLOW.parents[2]
        release_text = RELEASE_WORKFLOW.read_text(encoding="utf-8")
        action_text = (repo_root / ".github/actions/setup-rust-toolchain/action.yml").read_text(encoding="utf-8")
        script_checks = (repo_root / "scripts/ci-script-checks.sh").read_text(encoding="utf-8")

        self.assertNotIn("uses: dtolnay/rust-toolchain", self.text)
        self.assertNotIn("uses: dtolnay/rust-toolchain", release_text)

        for job_name in (
            "rust-build-linux",
            "rust-lint",
            "rust-build-macos",
            "rust-test-linux",
            "rust-test-macos",
            "postgres-contract",
            "release-check",
        ):
            body = extract_job_block(self.text, job_name)
            self.assertIn("uses: ./.github/actions/setup-rust-toolchain", body)

        build_linux = extract_job_block(self.text, "rust-build-linux")
        self.assertIn("components: rustfmt", build_linux)
        rust_lint = extract_job_block(self.text, "rust-lint")
        self.assertIn("needs: changes", rust_lint)
        self.assertIn("components: clippy", rust_lint)
        self.assertIn(
            "cargo clippy --locked --manifest-path hub-rs/Cargo.toml --workspace --all-targets --no-deps",
            rust_lint,
        )
        self.assertNotIn("-D warnings", rust_lint)
        for mac_job in ("rust-build-macos", "rust-test-macos"):
            mac_body = extract_job_block(self.text, mac_job)
            self.assertIn("self-hosted: ${{ needs.rust-plan.outputs.macos_self_hosted }}", mac_body)

        release_build = extract_job_block(release_text, "build", RELEASE_WORKFLOW)
        self.assertIn("uses: ./.github/actions/setup-rust-toolchain", release_build)
        self.assertIn("toolchain: 1.99.1", release_build)
        self.assertIn("self-hosted: ${{ matrix.self_hosted }}", release_build)

        self.assertIn("if: ${{ inputs.self-hosted == 'true' }}", action_text)
        self.assertIn('sh "$ACTION_PATH/../../../scripts/setup-self-hosted-rust.sh"', action_text)
        self.assertIn("if: ${{ inputs.self-hosted != 'true' || steps.local.outputs.used_local != 'true' }}", action_text)
        self.assertIn("uses: dtolnay/rust-toolchain@b725eda525362e7cf34af9a7243cac1e3f01a7ec", action_text)
        self.assertIn("python3 scripts/test-setup-self-hosted-rust.py", script_checks)

    def test_public_boundary_secret_is_wired_to_all_script_check_steps(self):
        release_text = RELEASE_WORKFLOW.read_text(encoding="utf-8")
        # Ensure we cover every single `sh scripts/ci-script-checks.sh` invocation across CI and Release.
        self.assertEqual(self.text.count("sh scripts/ci-script-checks.sh"), 2)
        self.assertEqual(release_text.count("sh scripts/ci-script-checks.sh"), 1)

        step_re = re.compile(
            r"(?m)^\s+- name:[^\n]*\n"
            r"(?:\s+if:[^\n]*\n)?"
            r"\s+env:\n"
            r"(?:\s+[A-Z0-9_]+:[^\n]*\n)*?"
            r"\s+STEVE_PUBLIC_BOUNDARY_PATTERNS:\s*\$\{\{\s*secrets\.STEVE_PUBLIC_BOUNDARY_PATTERNS\s*\}\}\n"
            r"(?:\s+[A-Z0-9_]+:[^\n]*\n)*?"
            r"\s+run:\s*sh scripts/ci-script-checks\.sh\b"
        )
        for wf_label, wf_text, job_name in (
            ("ci.yml", self.text, "scripts"),
            ("ci.yml", self.text, "rust-build-macos"),
            ("release.yml", release_text, "build"),
        ):
            with self.subTest(workflow=wf_label, job=job_name):
                body = extract_job_block(wf_text, job_name, CI_WORKFLOW if wf_label == "ci.yml" else RELEASE_WORKFLOW)
                self.assertRegex(
                    body,
                    step_re,
                    f"{wf_label} job `{job_name}` must pass STEVE_PUBLIC_BOUNDARY_PATTERNS secret to ci-script-checks.sh",
                )

    def test_pre_online_triggers_ref_scoped_concurrency_and_main_only_guards(self):
        trigger_match = re.search(
            r"(?ms)^on:\n(?P<body>(?:^(?:  [^\n]*|[ \t]*)\n)+)^permissions:",
            self.text,
        )
        self.assertIsNotNone(trigger_match, "top-level on: trigger block not found in ci.yml")
        trigger_body = trigger_match.group("body")
        self.assertRegex(trigger_body, r"(?ms)^  pull_request:\n(?:    [^\n]*\n)*?    branches:\s*\[main,\s*pre-online\]")
        self.assertRegex(trigger_body, r"(?ms)^  push:\n(?:    [^\n]*\n)*?    branches:\s*\[main,\s*pre-online\]")

        conc_match = re.search(
            r"(?ms)^concurrency:\n(?P<body>(?:^(?:  [^\n]*|[ \t]*)\n)+)^jobs:",
            self.text,
        )
        self.assertIsNotNone(conc_match, "top-level concurrency: block not found in ci.yml")
        conc_body = conc_match.group("body")
        self.assertIn(
            "group: ci-${{ (github.event_name == 'push' || github.event_name == 'pull_request') && github.ref || github.sha }}",
            conc_body,
        )
        self.assertNotIn("github.event_name == 'push' && 'main'", conc_body)
        self.assertIn("cancel-in-progress: ${{ github.event_name == 'pull_request' }}", conc_body)

        save_steps = [
            block
            for block in re.split(r"(?m)(?=^      - )", self.text)
            if "uses: actions/cache/save@" in block
        ]
        self.assertGreaterEqual(len(save_steps), 5)
        for step in save_steps:
            self.assertIn(
                "github.event_name == 'push' && github.ref == 'refs/heads/main'",
                step,
                f"cache save step must stay restricted to main pushes:\n{step}",
            )

        plan_body = extract_job_block(self.text, "rust-plan")
        self.assertIn("scripts/select-macos-runner.py --mode ci --allowed-ref refs/heads/main", plan_body)
        watchdog_body = extract_job_block(self.text, "macos-watchdog")
        self.assertIn("github.event_name == 'push' && github.ref == 'refs/heads/main'", watchdog_body)
        for mac_job in ("rust-build-macos", "rust-test-macos"):
            mac_body = extract_job_block(self.text, mac_job)
            self.assertIn(
                "runs-on: ${{ (github.event_name == 'push' && github.ref == 'refs/heads/main') "
                "&& fromJSON(needs.rust-plan.outputs.macos_runs_on) || 'macos-15' }}",
                mac_body,
            )
            self.assertRegex(mac_body, r"(?m)^    if: \$\{\{[^\n]*github\.event_name != 'pull_request'")

        pr_desc_text = PR_DESCRIPTION_WORKFLOW.read_text(encoding="utf-8")
        self.assertRegex(
            pr_desc_text,
            r"(?ms)^  pull_request:\n(?:    .*\n)*?    branches:\s*\[main,\s*pre-online\]",
        )


if __name__ == "__main__":
    unittest.main()
