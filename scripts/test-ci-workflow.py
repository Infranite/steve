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
RELEASE_WORKFLOW = Path(__file__).resolve().parents[1] / ".github/workflows/release.yml"
RERUN_WORKFLOW = Path(__file__).resolve().parents[1] / ".github/workflows/ci-rerun.yml"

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


def extract_job_block(text, job_name, workflow_path=CI_WORKFLOW):
    match = re.search(
        rf"^  {re.escape(job_name)}:\n(?P<body>(?:^(?:    .*|\s*)\n)*)",
        text,
        re.MULTILINE,
    )
    if not match:
        raise AssertionError(f"job {job_name!r} not found in {workflow_path}")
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

    def test_ci_self_hosted_macos_runner_routing_and_security_guards(self):
        plan = extract_job_block(self.text, "rust-plan")
        self.assertIn("scripts/select-macos-runner.py --mode ci --allowed-ref refs/heads/main", plan)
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

        for job_name in ("rust-build-macos", "rust-test-macos"):
            body = extract_job_block(self.text, job_name)
            self.assertIn(
                "runs-on: ${{ (github.event_name == 'push' && github.ref == 'refs/heads/main') "
                "&& fromJSON(needs.rust-plan.outputs.macos_runs_on) || 'macos-15' }}",
                body,
            )
            self.assertIn("scripts/prune-self-hosted-cache.py", body)

        build_macos = extract_job_block(self.text, "rust-build-macos")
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

    def test_release_workflow_self_hosted_macos_routing_and_hosted_publish(self):
        release_text = RELEASE_WORKFLOW.read_text(encoding="utf-8")
        plan = extract_job_block(release_text, "plan", RELEASE_WORKFLOW)
        self.assertIn("scripts/select-macos-runner.py --mode release --allowed-ref-prefix refs/tags/v", plan)
        self.assertIn("release_matrix:", plan)

        watchdog = extract_job_block(release_text, "macos-watchdog", RELEASE_WORKFLOW)
        self.assertIn("needs.plan.outputs.macos_self_hosted == 'true'", watchdog)
        self.assertIn("runs-on: ubuntu-22.04", watchdog)
        self.assertIn("actions: write", watchdog)
        self.assertIn('--stage "build (aarch64-apple-darwin)"', watchdog)
        self.assertIn('--stage "package (aarch64-apple-darwin)"', watchdog)

        build = extract_job_block(release_text, "build", RELEASE_WORKFLOW)
        self.assertIn("name: build (${{ matrix.target }})", build)
        self.assertIn("fromJSON(needs.plan.outputs.release_matrix)", build)
        self.assertIn("CARGO_TARGET_DIR=$RUNNER_WORKSPACE/cargo-target-release", build)
        self.assertIn("${CARGO_TARGET_DIR:-hub-rs/target}/release", build)
        self.assertIn("scripts/prune-self-hosted-cache.py", build)

        package = extract_job_block(release_text, "package", RELEASE_WORKFLOW)
        self.assertIn("name: package (${{ matrix.target }})", package)
        self.assertIn("fromJSON(needs.plan.outputs.release_matrix)", package)
        self.assertIn("scripts/prune-self-hosted-cache.py", package)

        # Release attestation uses `--deny-self-hosted-runners`, so `publish` must stay on hosted Ubuntu.
        publish = extract_job_block(release_text, "publish", RELEASE_WORKFLOW)
        self.assertIn("runs-on: ubuntu-24.04", publish)
        self.assertIn("--deny-self-hosted-runners", publish)

    def test_ci_rerun_workflow_covers_ci_and_release_failures_and_cancellations(self):
        rerun_text = RERUN_WORKFLOW.read_text(encoding="utf-8")
        self.assertIn("workflows: [CI, Release]", rerun_text)
        self.assertNotIn("branches: [main]", rerun_text)
        rerun_job = extract_job_block(rerun_text, "rerun", RERUN_WORKFLOW)
        self.assertIn("github.event.workflow_run.event == 'push'", rerun_job)
        self.assertIn("github.event.workflow_run.conclusion == 'failure'", rerun_job)
        self.assertIn("github.event.workflow_run.conclusion == 'cancelled'", rerun_job)
        self.assertIn("github.event.workflow_run.name == 'CI' && github.event.workflow_run.head_branch == 'main'", rerun_job)
        self.assertIn("github.event.workflow_run.name == 'Release'", rerun_job)
        self.assertIn('scripts/rerun-unacquired.py "$RUN_ID" "$ATTEMPT"', rerun_job)


if __name__ == "__main__":
    unittest.main()
