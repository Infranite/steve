#!/usr/bin/env python3
"""Unit tests for scripts/rerun-unacquired.py: hosted unacquired reruns, watchdog-cancelled
self-hosted fallback reruns, mid-run runner disconnect reruns (with realistic GitHub teardown
steps), tag-push newer-run checks, and strict refusal of real failures."""
import contextlib
import importlib.util
import io
from pathlib import Path
import sys
import unittest

sys.dont_write_bytecode = True

spec = importlib.util.spec_from_file_location("rerun_unacquired", Path(__file__).with_name("rerun-unacquired.py"))
assert spec is not None and spec.loader is not None
rerun = importlib.util.module_from_spec(spec)
sys.modules[spec.name] = rerun
spec.loader.exec_module(rerun)

NOT_ACQUIRED = "The job was not acquired by Runner of type hosted even after multiple attempts"
SELF_HOSTED_NOT_ACQUIRED = "The job was not acquired by Runner of type self-hosted even after multiple attempts"
CAPACITY = "Due to capacity constraints, jobs targeting macOS arm64 runners may experience longer queue times."
WATCHDOG_NOTE = f"{rerun.WATCHDOG_CANCEL_MARKER}: queued_timeout job=rust-build (macos-15) waited=480s limit=480s"
LOST_COMM = "The self-hosted runner: macos-arm64-runner lost communication with the server. Verify the machine is running and has a healthy network connection."
SHUTDOWN_SIGNAL = "The runner has received a shutdown signal. This can happen when the runner service is stopped, or a manually started runner is canceled."


def job(id, name, conclusion="success", steps=3, step_conclusions=None, step_specs=None):
    if step_specs is not None:
        step_list = [
            {"number": n + 1, "name": step_name, "conclusion": step_conclusion}
            for n, (step_name, step_conclusion) in enumerate(step_specs)
        ]
    elif step_conclusions is not None:
        step_list = [{"number": n + 1, "name": f"step-{n + 1}", "conclusion": c} for n, c in enumerate(step_conclusions)]
    else:
        step_list = [{"number": n + 1} for n in range(steps)]
    return {"id": id, "name": name, "conclusion": conclusion, "steps": step_list}


def unacquired(id, name):
    return job(id, name, "cancelled", steps=0)


NOTES = {}


def annotations(j):
    return NOTES.get(j["id"], [])


def run_44562771299():
    """The run that showed it: three macOS jobs unacquired, the macOS `rust` job and the gate failing after."""
    NOTES.clear()
    NOTES.update({4: [NOT_ACQUIRED, CAPACITY], 5: [NOT_ACQUIRED, CAPACITY], 6: [NOT_ACQUIRED]})
    return [job(1, "scripts"), job(2, "web"), job(3, "rust-test (ubuntu-22.04, 1/4)"),
            unacquired(4, "apple"), unacquired(5, "rust-test (macos-15, 1/2)"),
            unacquired(6, "rust-test (macos-15, 2/2)"), job(7, "rust (ubuntu-22.04)"),
            job(8, "rust (macos-15)", "failure", steps=6), job(9, "CI gate", "failure", steps=3)]


class Decide(unittest.TestCase):
    def test_only_unacquired_jobs_and_their_reporters_failed(self):
        dec = rerun.decide(run_44562771299(), annotations, attempt=1)
        self.assertIsNone(dec.refusal)
        self.assertEqual(dec.mode, rerun.RerunMode.FAILED_JOBS)
        self.assertIn("apple", dec.why)

    def test_self_hosted_unacquired_requests_full_rerun_for_hosted_fallback(self):
        NOTES.clear()
        NOTES[10] = [SELF_HOSTED_NOT_ACQUIRED]
        jobs = [
            job(1, "scripts"),
            unacquired(10, "rust-build (macos-15)"),
            job(11, "CI gate", "failure", steps=3),
        ]
        dec = rerun.decide(jobs, annotations, attempt=1)
        self.assertIsNone(dec.refusal)
        self.assertEqual(dec.mode, rerun.RerunMode.FULL_RUN)
        self.assertIn("rust-build (macos-15)", dec.why)

    def test_three_reruns_at_most(self):
        for attempt in (2, 3):
            self.assertIsNotNone(rerun.decide(run_44562771299(), annotations, attempt).why)
        dec = rerun.decide(run_44562771299(), annotations, attempt=4)
        self.assertIsNone(dec.why)
        self.assertIn("3 times", dec.refusal)

    def test_a_job_that_ran_and_failed_is_never_rerun(self):
        jobs = run_44562771299()
        jobs[2] = job(3, "rust-test (ubuntu-22.04, 1/4)", "failure", steps=20)
        dec = rerun.decide(jobs, annotations, attempt=1)
        self.assertIsNone(dec.why)
        self.assertIn("rust-test (ubuntu-22.04, 1/4) ran", dec.refusal)

    def test_a_cancelled_job_without_the_annotation_is_not_a_missing_runner(self):
        jobs = run_44562771299()
        NOTES[4] = [CAPACITY]  # queued long, but GitHub did not say it gave up
        dec = rerun.decide(jobs, annotations, attempt=1)
        self.assertIsNone(dec.why)
        self.assertIn("apple", dec.refusal)

    def test_a_job_with_steps_is_not_unacquired_even_with_the_annotation(self):
        jobs = run_44562771299()
        jobs[3] = job(4, "apple", "cancelled", steps=2)
        dec = rerun.decide(jobs, annotations, attempt=1)
        self.assertIsNone(dec.why)
        self.assertIn("apple ran", dec.refusal)

    def test_a_platforms_rust_job_counts_as_a_reporter_only_when_its_shards_went_unacquired(self):
        NOTES.clear()
        NOTES[4] = [NOT_ACQUIRED]
        jobs = [unacquired(4, "apple"), job(8, "rust (macos-15)", "failure", steps=6),
                job(9, "CI gate", "failure")]
        dec = rerun.decide(jobs, annotations, attempt=1)
        self.assertIsNone(dec.why)
        self.assertIn("rust (macos-15) ran", dec.refusal)

    def test_nothing_failed_or_nothing_unacquired(self):
        NOTES.clear()
        self.assertEqual(rerun.decide([job(1, "web")], annotations, 1), rerun.RerunDecision(None, "no failed job"))
        dec = rerun.decide([job(9, "CI gate", "failure")], annotations, 1)
        self.assertIsNone(dec.why)
        self.assertIn("want of a runner", dec.refusal)

    def test_unacquired_rust_build_permits_rerun_while_failed_build_blocks_it(self):
        NOTES.clear()
        NOTES[10] = [NOT_ACQUIRED, CAPACITY]
        # Build unacquired; dependent macOS shards and verifier skipped; CI gate fails -> rerun allowed.
        jobs = [
            job(1, "scripts"),
            job(2, "rust-build (ubuntu-22.04)"),
            job(3, "rust-test (ubuntu-22.04, 1/4)"),
            job(4, "rust (ubuntu-22.04)"),
            unacquired(10, "rust-build (macos-15)"),
            job(11, "rust-test (macos-15, 1/2)", "skipped", steps=0),
            job(12, "rust-test (macos-15, 2/2)", "skipped", steps=0),
            job(13, "rust (macos-15)", "skipped", steps=0),
            job(14, "CI gate", "failure", steps=3),
        ]
        dec = rerun.decide(jobs, annotations, attempt=1)
        self.assertIsNone(dec.refusal)
        self.assertEqual(dec.mode, rerun.RerunMode.FAILED_JOBS)
        self.assertIn("rust-build (macos-15)", dec.why)

        # Even if `rust (macos-15)` ran and failed as a reporter, unacquired `rust-build (macos-15)` covers it.
        jobs[7] = job(13, "rust (macos-15)", "failure", steps=4)
        dec = rerun.decide(jobs, annotations, attempt=1)
        self.assertIsNone(dec.refusal)
        self.assertIn("rust-build (macos-15)", dec.why)

        # A `rust-build (macos-15)` that ran steps and failed is a real compile error, never rerun.
        jobs[4] = job(10, "rust-build (macos-15)", "failure", steps=8)
        dec = rerun.decide(jobs, annotations, attempt=1)
        self.assertIsNone(dec.why)
        self.assertIn("want of a runner", dec.refusal)

    def test_watchdog_cancel_requests_full_rerun_when_no_real_failure_occurred(self):
        NOTES.clear()
        NOTES[20] = [WATCHDOG_NOTE]
        jobs = [
            job(1, "scripts", "success"),
            job(2, "web", "success"),
            job(3, "rust-build (ubuntu-22.04)", "cancelled", step_conclusions=["success", "success", "cancelled"]),
            job(4, "rust-build (macos-15)", "cancelled", steps=0),
            job(5, "apple", "cancelled", step_conclusions=["success", "cancelled"]),
            job(20, "macOS runner watchdog", "failure", step_conclusions=["success", "failure"]),
            job(9, "CI gate", "failure", steps=2),
        ]
        dec = rerun.decide(jobs, annotations, attempt=1)
        self.assertIsNone(dec.refusal)
        self.assertEqual(dec.mode, rerun.RerunMode.FULL_RUN)
        self.assertIn("watchdog", dec.why)

    def test_watchdog_cancel_refused_if_another_job_already_failed(self):
        NOTES.clear()
        NOTES[20] = [WATCHDOG_NOTE]
        jobs = [
            job(1, "scripts", "success"),
            job(2, "web", "failure", step_conclusions=["success", "failure"]),
            job(4, "rust-build (macos-15)", "cancelled", steps=0),
            job(20, "macOS runner watchdog", "cancelled", steps=2),
            job(9, "CI gate", "failure", steps=2),
        ]
        dec = rerun.decide(jobs, annotations, attempt=1)
        self.assertIsNone(dec.why)
        self.assertIn("web ended failure", dec.refusal)

    def test_watchdog_cancel_refused_if_cancelled_job_had_a_failed_step(self):
        NOTES.clear()
        NOTES[20] = [WATCHDOG_NOTE]
        jobs = [
            job(1, "scripts", "success"),
            job(3, "rust-test (ubuntu-22.04, 1/4)", "cancelled", step_conclusions=["success", "failure", "cancelled"]),
            job(4, "rust-build (macos-15)", "cancelled", steps=0),
            job(20, "macOS runner watchdog", "cancelled", steps=2),
            job(9, "CI gate", "failure", steps=2),
        ]
        dec = rerun.decide(jobs, annotations, attempt=1)
        self.assertIsNone(dec.why)
        self.assertIn("failed step before watchdog cancel", dec.refusal)

    def test_manual_cancellation_without_watchdog_marker_is_refused(self):
        NOTES.clear()
        jobs = [
            job(1, "scripts", "success"),
            job(4, "rust-build (macos-15)", "cancelled", steps=0),
            job(20, "macOS runner watchdog", "cancelled", steps=2),
            job(9, "CI gate", "failure", steps=2),
        ]
        dec = rerun.decide(jobs, annotations, attempt=1)
        self.assertIsNone(dec.why)
        self.assertIn("want of a runner", dec.refusal)

    def test_mid_run_runner_lost_with_trailing_teardown_steps_requests_full_rerun(self):
        # Realistic GitHub Actions step payload: interrupted work step marked `failure`,
        # followed by `if: always()` cache prune, `Post Run actions/checkout`, and `Complete job`
        # all recorded as `success`.
        for case_name, trailing in (
            (
                "prune_post_complete",
                [
                    (rerun.PRUNE_STEP_NAME, "success"),
                    ("Post Run actions/checkout@11d5960a326750d5838078e36cf38b85af677262", "success"),
                    ("Complete job", "success"),
                ],
            ),
            (
                "only_complete_job",
                [
                    ("Complete job", "success"),
                ],
            ),
        ):
            with self.subTest(case=case_name):
                NOTES.clear()
                NOTES[10] = [LOST_COMM]
                steps = [
                    ("Set up job", "success"),
                    ("Run actions/checkout", "success"),
                    ("Compile, archive Rust tests, and record the full inventory", "failure"),
                    ("Rust doctests (reuse the compiled workspace)", "skipped"),
                    *trailing,
                ]
                jobs = [
                    job(1, "scripts", "success"),
                    job(2, "rust-build (ubuntu-22.04)", "success"),
                    job(10, "rust-build (macos-15)", "failure", step_specs=steps),
                    job(11, "rust-test (macos-15, 1/1)", "skipped", steps=0),
                    job(13, "rust (macos-15)", "skipped", steps=0),
                    job(14, "CI gate", "failure", steps=2),
                ]
                dec = rerun.decide(jobs, annotations, attempt=1)
                self.assertIsNone(dec.refusal)
                self.assertEqual(dec.mode, rerun.RerunMode.FULL_RUN)
                self.assertIn("rust-build (macos-15)", dec.why)

    def test_mid_run_runner_shutdown_signal_requests_full_rerun_in_release(self):
        NOTES.clear()
        NOTES[30] = [SHUTDOWN_SIGNAL]
        jobs = [
            job(1, "plan", "success"),
            job(2, "web", "success"),
            job(3, "build (x86_64-unknown-linux-gnu)", "success"),
            job(
                30,
                "build (aarch64-apple-darwin)",
                "cancelled",
                step_specs=[
                    ("Set up job", "success"),
                    ("Build native CLI, Hub, Node and keyhelper", "cancelled"),
                    ("Post Run actions/checkout", "success"),
                    ("Complete job", "success"),
                ],
            ),
            job(31, "publish", "skipped", steps=0),
            job(32, "macOS runner watchdog", "success"),
        ]
        dec = rerun.decide(jobs, annotations, attempt=1)
        self.assertIsNone(dec.refusal)
        self.assertEqual(dec.mode, rerun.RerunMode.FULL_RUN)
        self.assertIn("build (aarch64-apple-darwin)", dec.why)

    def test_real_failure_followed_by_runner_crash_during_teardown_or_report_is_refused(self):
        for case_name, steps in (
            (
                "real_test_failure_then_report_then_crash",
                [
                    ("Set up job", "success"),
                    ("Rust tests", "failure"),
                    ("Rust test report (first-attempt failures remain failures)", "success"),
                    (rerun.PRUNE_STEP_NAME, "cancelled"),
                    ("Complete job", "success"),
                ],
            ),
            (
                "real_compile_failure_then_crash_in_prune",
                [
                    ("Set up job", "success"),
                    ("Compile, archive Rust tests, and record the full inventory", "failure"),
                    (rerun.PRUNE_STEP_NAME, "cancelled"),
                ],
            ),
        ):
            with self.subTest(case=case_name):
                NOTES.clear()
                NOTES[10] = [LOST_COMM]
                jobs = [
                    job(1, "scripts", "success"),
                    job(10, "rust-test (macos-15, 1/1)", "failure", step_specs=steps),
                    job(14, "CI gate", "failure", steps=2),
                ]
                dec = rerun.decide(jobs, annotations, attempt=1)
                self.assertIsNone(dec.why)
                self.assertIn("want of a runner", dec.refusal)

    def test_self_hosted_local_archive_missing_requests_full_rerun_without_annotations(self):
        NOTES.clear()
        jobs = [
            job(1, "scripts", "success"),
            job(10, "rust-build (macos-15)", "success"),
            job(
                11,
                "rust-test (macos-15, 1/1)",
                "failure",
                step_specs=[
                    ("Set up job", "success"),
                    ("Locate local compiled Rust test archive on self-hosted runner", "success"),
                    (rerun.REQUIRE_LOCAL_ARCHIVE_STEP_NAME, "failure"),
                    ("Extract archive and record shard test list", "skipped"),
                    (rerun.PRUNE_STEP_NAME, "success"),
                    ("Complete job", "success"),
                ],
            ),
            job(13, "rust (macos-15)", "skipped", steps=0),
            job(14, "CI gate", "failure", steps=2),
        ]
        dec = rerun.decide(
            jobs,
            lambda j: self.fail("Path 4 must not inspect annotations for rust-test") if j["id"] == 11 else [],
            attempt=1,
        )
        self.assertIsNone(dec.refusal)
        self.assertEqual(dec.mode, rerun.RerunMode.FULL_RUN)
        self.assertIn("rust-test (macos-15, 1/1)", dec.why)

    def test_self_hosted_local_archive_missing_refuses_non_matching_jobs_text_or_failures(self):
        # 1. Unrelated web failure alongside missing archive must NOT be rerun.
        NOTES.clear()
        jobs_other = [
            job(2, "web", "failure", steps=5),
            job(
                11,
                "rust-test (macos-15, 1/1)",
                "failure",
                step_specs=[
                    ("Set up job", "success"),
                    ("Locate local compiled Rust test archive on self-hosted runner", "success"),
                    (rerun.REQUIRE_LOCAL_ARCHIVE_STEP_NAME, "failure"),
                    (rerun.PRUNE_STEP_NAME, "success"),
                ],
            ),
            job(14, "CI gate", "failure", steps=2),
        ]
        dec_other = rerun.decide(jobs_other, annotations, attempt=1)
        self.assertIsNone(dec_other.why)
        self.assertIn("web ran and ended failure", dec_other.refusal)

        # 2. Prior failed step in the same job before Require step must NOT be rerun.
        NOTES.clear()
        jobs_prior = [
            job(
                11,
                "rust-test (macos-15, 1/1)",
                "failure",
                step_specs=[
                    ("Set up job", "success"),
                    ("Install checksum-pinned nextest from the official release", "failure"),
                    (rerun.REQUIRE_LOCAL_ARCHIVE_STEP_NAME, "failure"),
                    (rerun.PRUNE_STEP_NAME, "success"),
                ],
            ),
            job(14, "CI gate", "failure", steps=2),
        ]
        dec_prior = rerun.decide(jobs_prior, annotations, attempt=1)
        self.assertIsNone(dec_prior.why)
        self.assertIn("want of a runner", dec_prior.refusal)

        # 3. Failed trailing teardown after Require failure must NOT be rerun.
        NOTES.clear()
        jobs_teardown_fail = [
            job(
                11,
                "rust-test (macos-15, 1/1)",
                "failure",
                step_specs=[
                    ("Set up job", "success"),
                    ("Locate local compiled Rust test archive on self-hosted runner", "success"),
                    (rerun.REQUIRE_LOCAL_ARCHIVE_STEP_NAME, "failure"),
                    (rerun.PRUNE_STEP_NAME, "failure"),
                    ("Complete job", "success"),
                ],
            ),
            job(14, "CI gate", "failure", steps=2),
        ]
        dec_td = rerun.decide(jobs_teardown_fail, annotations, attempt=1)
        self.assertIsNone(dec_td.why)
        self.assertIn("want of a runner", dec_td.refusal)

        # 4. Locate step failing directly (config/security error) even WITH marker text in annotation must NOT rerun.
        NOTES.clear()
        NOTES[11] = ["STEVE_SELF_HOSTED_LOCAL_ARCHIVE_MISSING"]
        jobs_locate_fail = [
            job(
                11,
                "rust-test (macos-15, 1/1)",
                "failure",
                step_specs=[
                    ("Set up job", "success"),
                    ("Locate local compiled Rust test archive on self-hosted runner", "failure"),
                    (rerun.REQUIRE_LOCAL_ARCHIVE_STEP_NAME, "skipped"),
                    (rerun.PRUNE_STEP_NAME, "success"),
                ],
            ),
            job(14, "CI gate", "failure", steps=2),
        ]
        dec_locate = rerun.decide(jobs_locate_fail, annotations, attempt=1)
        self.assertIsNone(dec_locate.why)
        self.assertIn("want of a runner", dec_locate.refusal)

        # 5. Non-`rust-test (macos-15, ...)` jobs failing a step of the same name must NOT trigger rerun.
        for wrong_job_name in ("rust-test (ubuntu-22.04, 1/2)", "rust-build (macos-15)", "web"):
            with self.subTest(wrong_job_name=wrong_job_name):
                NOTES.clear()
                jobs_wrong = [
                    job(
                        11,
                        wrong_job_name,
                        "failure",
                        step_specs=[
                            ("Set up job", "success"),
                            (rerun.REQUIRE_LOCAL_ARCHIVE_STEP_NAME, "failure"),
                        ],
                    ),
                    job(14, "CI gate", "failure", steps=2),
                ]
                dec_wrong = rerun.decide(jobs_wrong, annotations, attempt=1)
                self.assertIsNone(dec_wrong.why)
                self.assertIn("want of a runner", dec_wrong.refusal)


class Main(unittest.TestCase):
    def calls(self, jobs, notes, numbers=(7,), head_branch="main", workflow_runs=None):
        asked = []

        def call(path, method="GET"):
            asked.append((method, path))
            if path.startswith("actions/runs/") and path.count("/") == 2:
                return {
                    "id": int(path.rsplit("/", 1)[1]),
                    "workflow_id": 99,
                    "run_number": 7,
                    "head_branch": head_branch,
                }
            if path.startswith("actions/workflows/99/runs"):
                if workflow_runs is not None:
                    return {"workflow_runs": list(workflow_runs)}
                return {
                    "workflow_runs": [
                        {"id": n, "run_number": n, "head_branch": head_branch, "html_url": f"run/{n}"}
                        for n in numbers
                    ]
                }
            if "/jobs?" in path:
                return {"total_count": len(jobs), "jobs": jobs}
            if path.startswith("check-runs/"):
                return [{"message": m} for m in notes.get(int(path.split("/")[1]), [])]
            return None
        return asked, call

    def test_requests_the_rerun_of_failed_jobs(self):
        jobs = run_44562771299()
        asked, call = self.calls(jobs, dict(NOTES))
        with contextlib.redirect_stdout(io.StringIO()) as out:
            self.assertEqual(rerun.main(["44562771299", "1"], env={}, call=call), 0)
        self.assertIn(("GET", "actions/workflows/99/runs?branch=main&event=push&per_page=20"), asked)
        self.assertIn(("POST", "actions/runs/44562771299/rerun-failed-jobs"), asked)
        self.assertIn("Rerun of the failed jobs requested", out.getvalue())

    def test_requests_full_run_rerun_on_watchdog_cancel(self):
        notes = {20: [WATCHDOG_NOTE]}
        jobs = [
            job(4, "rust-build (macos-15)", "cancelled", steps=0),
            job(20, "macOS runner watchdog", "failure", step_conclusions=["success", "failure"]),
            job(9, "CI gate", "failure", steps=2),
        ]
        asked, call = self.calls(jobs, notes)
        with contextlib.redirect_stdout(io.StringIO()) as out:
            self.assertEqual(rerun.main(["555001", "1"], env={}, call=call), 0)
        self.assertIn(("POST", "actions/runs/555001/rerun"), asked)
        self.assertIn("Full run rerun requested (hosted fallback)", out.getvalue())

    def test_release_tag_newer_run_filters_client_side_without_branch_param(self):
        notes = {30: [LOST_COMM]}
        jobs = [
            job(1, "plan", "success"),
            job(
                30,
                "build (aarch64-apple-darwin)",
                "failure",
                step_specs=[
                    ("Set up job", "success"),
                    ("Build native CLI, Hub, Node and keyhelper", "failure"),
                    (rerun.PRUNE_STEP_NAME, "success"),
                    ("Complete job", "success"),
                ],
            ),
        ]
        # Another tag (`v0.23.1`) with a higher run_number must NOT block rerunning `v0.23.0`.
        asked, call = self.calls(
            jobs,
            notes,
            head_branch="v0.23.0",
            workflow_runs=[
                {"id": 8, "run_number": 8, "head_branch": "v0.23.1", "html_url": "run/8"},
                {"id": 7, "run_number": 7, "head_branch": "v0.23.0", "html_url": "run/7"},
            ],
        )
        with contextlib.redirect_stdout(io.StringIO()) as out:
            self.assertEqual(rerun.main(["777001", "1"], env={}, call=call), 0)
        self.assertIn(("GET", "actions/workflows/99/runs?event=push&per_page=20"), asked)
        self.assertIn(("POST", "actions/runs/777001/rerun"), asked)
        self.assertIn("Full run rerun requested (hosted fallback)", out.getvalue())

        # A newer run on the SAME tag (`v0.23.0`) DOES block rerunning.
        asked2, call2 = self.calls(
            jobs,
            notes,
            head_branch="v0.23.0",
            workflow_runs=[
                {"id": 9, "run_number": 9, "head_branch": "v0.23.0", "html_url": "run/9"},
                {"id": 7, "run_number": 7, "head_branch": "v0.23.0", "html_url": "run/7"},
            ],
        )
        with contextlib.redirect_stdout(io.StringIO()) as out2:
            self.assertEqual(rerun.main(["777001", "1"], env={}, call=call2), 0)
        self.assertNotIn("POST", [m for m, _ in asked2])
        self.assertIn("a newer push run exists (run/9)", out2.getvalue())

    def test_does_not_rerun_a_real_failure(self):
        jobs = run_44562771299()
        jobs[1] = job(2, "web", "failure", steps=9)
        asked, call = self.calls(jobs, dict(NOTES))
        with contextlib.redirect_stdout(io.StringIO()) as out:
            self.assertEqual(rerun.main(["44562771299", "1"], env={}, call=call), 0)
        self.assertNotIn("POST", [m for m, _ in asked])
        self.assertIn("Not rerun: web ran and ended failure", out.getvalue())

    def test_a_newer_push_run_is_not_displaced(self):
        # a rerun re-enters the ci-main group and would cancel the newer push's pending run
        asked, call = self.calls(run_44562771299(), dict(NOTES), numbers=(7, 8))
        with contextlib.redirect_stdout(io.StringIO()) as out:
            self.assertEqual(rerun.main(["44562771299", "1"], env={}, call=call), 0)
        self.assertNotIn("POST", [m for m, _ in asked])
        self.assertIn("a newer push run exists (run/8)", out.getvalue())

    def test_an_unanswered_question_is_not_a_rerun(self):
        def call(path, method="GET"):
            raise OSError("GitHub did not answer")
        with contextlib.redirect_stdout(io.StringIO()) as out:
            self.assertEqual(rerun.main(["1", "1"], env={}, call=call), 0)
        self.assertIn("could not tell", out.getvalue())


if __name__ == "__main__":
    unittest.main()
