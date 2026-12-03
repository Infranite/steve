#!/usr/bin/env python3
"""Unit tests for `scripts/ci-changes.py` path classification, pagination, and fail-closed guards."""
from __future__ import annotations

import contextlib
import importlib.util
import io
import json
from pathlib import Path
import sys
import tempfile
import tomllib
import unittest

SCRIPT = Path(__file__).with_name("ci-changes.py")
spec = importlib.util.spec_from_file_location("ci_changes", SCRIPT)
assert spec is not None and spec.loader is not None
ci_changes = importlib.util.module_from_spec(spec)
sys.modules[spec.name] = ci_changes
spec.loader.exec_module(ci_changes)

REPO_ROOT = Path(__file__).resolve().parents[1]
BEFORE = "a" * 40
SHA = "b" * 40


class ClassifyPathsTests(unittest.TestCase):
    def test_docs_and_unrelated_scripts_pr_skips_all_heavy_groups(self):
        for path in (
            "README.md",
            "CONTRIBUTING.md",
            "docs/architecture.md",
            "ops/cut-release.py",
            "ops/test-cut-release.py",
            "scripts/format-locales.py",
            "scripts/test-ci-workflow.py",
        ):
            with self.subTest(path=path):
                flags = ci_changes.classify_paths([path], event_name="pull_request")
                self.assertEqual(
                    flags,
                    ci_changes.ChangeFlags(
                        rust=False,
                        web=False,
                        web_dist=False,
                        postgres=False,
                        release_check=False,
                        apple=False,
                    ),
                )

    def test_pure_web_ui_pr_skips_rust_postgres_release_check_and_apple(self):
        for path in (
            "web/src/App.tsx",
            "web/test/auto.browser.mjs",
            "docs/assets/brand/steve-mark.svg",
            "docs/assets/brand/social-preview-light.png",
            "package.json",
            "package-lock.json",
        ):
            with self.subTest(path=path):
                flags = ci_changes.classify_paths([path], event_name="pull_request")
                self.assertEqual(
                    flags,
                    ci_changes.ChangeFlags(
                        rust=False,
                        web=True,
                        web_dist=True,
                        postgres=False,
                        release_check=False,
                        apple=False,
                    ),
                )

    def test_generated_web_bindings_trigger_both_web_and_rust(self):
        flags = ci_changes.classify_paths(["web/src/gen/harness-meta.json"], event_name="pull_request")
        self.assertEqual(
            flags,
            ci_changes.ChangeFlags(
                rust=True,
                web=True,
                web_dist=True,
                postgres=False,
                release_check=False,
                apple=False,
            ),
        )

    def test_non_store_rust_pr_skips_web_tests_postgres_and_apple(self):
        for path in (
            "hub-rs/crates/steve-hub/src/metrics.rs",
            "hub-rs/crates/steve-github/src/lib.rs",
            "hub-rs/crates/steve-flow/src/lib.rs",
        ):
            with self.subTest(path=path):
                flags = ci_changes.classify_paths([path], event_name="pull_request")
                self.assertEqual(
                    flags,
                    ci_changes.ChangeFlags(
                        rust=True,
                        web=False,
                        web_dist=True,
                        postgres=False,
                        release_check=True,
                        apple=False,
                    ),
                )

    def test_store_and_workspace_manifest_pr_triggers_postgres(self):
        for path in (
            "hub-rs/crates/steve-store/src/lib.rs",
            "hub-rs/crates/steve-store-sqlite/src/lib.rs",
            "hub-rs/crates/steve-node-api/src/lib.rs",
            "hub-rs/crates/steve-channel-api/src/lib.rs",
            "hub-rs/Cargo.toml",
            "hub-rs/Cargo.lock",
        ):
            with self.subTest(path=path):
                flags = ci_changes.classify_paths([path], event_name="pull_request")
                self.assertTrue(flags.rust)
                self.assertTrue(flags.postgres)
                self.assertTrue(flags.release_check)
                self.assertFalse(flags.web)
                self.assertFalse(flags.apple)

    def test_steve_types_and_cross_read_rust_files_trigger_web_tests(self):
        flags_types = ci_changes.classify_paths(["hub-rs/crates/steve-types/src/lib.rs"], event_name="pull_request")
        self.assertEqual(
            flags_types,
            ci_changes.ChangeFlags(
                rust=True,
                web=True,
                web_dist=True,
                postgres=True,
                release_check=True,
                apple=False,
            ),
        )
        for path in (
            "hub-rs/crates/steve-harness-spec/src/builtins.toml",
            "hub-rs/crates/steve-mcp/src/tools.json",
            "hub-rs/crates/steve-channels/src/respond.rs",
            "hub-rs/crates/steve-channels/src/outbound.rs",
            "hub-rs/crates/steve-core/src/workflow_run.rs",
        ):
            with self.subTest(path=path):
                flags = ci_changes.classify_paths([path], event_name="pull_request")
                self.assertTrue(flags.rust)
                self.assertTrue(flags.web)
                self.assertTrue(flags.web_dist)
                self.assertFalse(flags.postgres)

    def test_apple_and_packaging_paths_trigger_only_their_required_groups(self):
        apple_flags = ci_changes.classify_paths(["apple/SteveClient/App.swift"], event_name="pull_request")
        self.assertEqual(
            apple_flags,
            ci_changes.ChangeFlags(
                rust=False,
                web=False,
                web_dist=True,
                postgres=False,
                release_check=False,
                apple=True,
            ),
        )
        for path in ("packaging/homebrew/tap/sync.py", "LICENSE"):
            with self.subTest(path=path):
                pkg_flags = ci_changes.classify_paths([path], event_name="pull_request")
                self.assertEqual(
                    pkg_flags,
                    ci_changes.ChangeFlags(
                        rust=False,
                        web=False,
                        web_dist=True,
                        postgres=False,
                        release_check=True,
                        apple=False,
                    ),
                )
        for path in ("web/vite.config.ts", "web/public/favicon.svg"):
            with self.subTest(path=path):
                web_pkg_flags = ci_changes.classify_paths([path], event_name="pull_request")
                self.assertEqual(
                    web_pkg_flags,
                    ci_changes.ChangeFlags(
                        rust=False,
                        web=True,
                        web_dist=True,
                        postgres=False,
                        release_check=True,
                        apple=False,
                    ),
                )
        rel_script_flags = ci_changes.classify_paths(["scripts/package-release.py"], event_name="pull_request")
        self.assertEqual(
            rel_script_flags,
            ci_changes.ChangeFlags(
                rust=True,
                web=False,
                web_dist=True,
                postgres=False,
                release_check=True,
                apple=False,
            ),
        )
        action_flags = ci_changes.classify_paths(
            [".github/actions/setup-rust-toolchain/action.yml"],
            event_name="pull_request",
        )
        self.assertEqual(
            action_flags,
            ci_changes.ChangeFlags(
                rust=True,
                web=False,
                web_dist=True,
                postgres=True,
                release_check=True,
                apple=False,
            ),
        )
        for path in (
            "scripts/select-macos-runner.py",
            "scripts/self-hosted-local-archive.py",
            "scripts/setup-self-hosted-rust.sh",
            "scripts/slim-nextest-archive.py",
            "scripts/download-ci-artifact.py",
        ):
            with self.subTest(path=path):
                rust_script_flags = ci_changes.classify_paths([path], event_name="pull_request")
                self.assertEqual(
                    rust_script_flags,
                    ci_changes.ChangeFlags(
                        rust=True,
                        web=False,
                        web_dist=False,
                        postgres=False,
                        release_check=False,
                        apple=False,
                    ),
                )

    def test_workflow_gating_files_trigger_all_groups(self):
        for path in ci_changes.WORKFLOW_GATE_EXACT:
            with self.subTest(path=path):
                self.assertEqual(
                    ci_changes.classify_paths([path], event_name="pull_request"),
                    ci_changes.ChangeFlags.all_true(),
                )

    def test_main_push_always_runs_full_non_extended_suites(self):
        flags = ci_changes.classify_paths(["README.md"], event_name="push")
        self.assertEqual(
            flags,
            ci_changes.ChangeFlags(
                rust=True,
                web=False,
                web_dist=True,
                postgres=True,
                release_check=True,
                apple=True,
            ),
        )
        web_flags = ci_changes.classify_paths(["web/src/App.tsx"], event_name="push")
        self.assertEqual(web_flags, ci_changes.ChangeFlags.all_true())

    def test_postgres_prefixes_cover_steve_store_transitive_workspace_deps(self):
        deps: dict[str, set[str]] = {}
        for manifest in (REPO_ROOT / "hub-rs/crates").glob("*/Cargo.toml"):
            data = tomllib.loads(manifest.read_text(encoding="utf-8"))
            name = data["package"]["name"]
            local: set[str] = set()
            for sec in ("dependencies", "dev-dependencies", "build-dependencies"):
                for dep_name, spec_val in data.get(sec, {}).items():
                    if isinstance(spec_val, dict) and "path" in spec_val:
                        local.add(dep_name)
            deps[name] = local
        seen, todo = set(), ["steve-store"]
        while todo:
            cur = todo.pop()
            if cur in seen:
                continue
            seen.add(cur)
            todo.extend(deps.get(cur, ()))
        for crate in sorted(seen):
            prefix = f"hub-rs/crates/{crate}/"
            self.assertIn(
                prefix,
                ci_changes.POSTGRES_PREFIXES,
                f"steve-store transitive dependency {crate!r} missing from POSTGRES_PREFIXES",
            )


class MainAndApiTests(unittest.TestCase):
    def setUp(self):
        self.tmp = tempfile.TemporaryDirectory()
        self.addCleanup(self.tmp.cleanup)
        self.dir = Path(self.tmp.name)
        self.out = self.dir / "output"
        self.event = self.dir / "event.json"

    def run_main(self, event_name: str, payload: dict, answers: dict[str, tuple[object, str]]):
        self.event.write_text(json.dumps(payload), encoding="utf-8")
        self.out.unlink(missing_ok=True)
        env = {
            "GITHUB_EVENT_NAME": event_name,
            "GITHUB_EVENT_PATH": str(self.event),
            "GITHUB_OUTPUT": str(self.out),
            "GITHUB_REPOSITORY": "o/r",
            "GITHUB_SHA": SHA,
            "GITHUB_API_URL": "https://api.example.invalid",
        }
        asked: list[str] = []

        def fake_get(url: str):
            asked.append(url)
            res = answers[url]
            if isinstance(res, Exception):
                raise res
            return res

        buf = io.StringIO()
        with contextlib.redirect_stdout(buf):
            code = ci_changes.main([], env=env, get=fake_get)
        self.assertEqual(code, 0)
        parsed = dict(line.split("=", 1) for line in self.out.read_text(encoding="utf-8").splitlines())
        return parsed, asked, buf.getvalue()

    def test_pr_pagination_and_rename_previous_filename(self):
        p1 = "https://api.example.invalid/repos/o/r/pulls/42/files?per_page=100"
        p2 = "https://api.example.invalid/repos/o/r/pulls/42/files?per_page=100&page=2"
        answers = {
            p1: ([{"filename": "README.md"}], f'<{p2}>; rel="next"'),
            p2: ([{"filename": "docs/moved.md", "previous_filename": "hub-rs/crates/steve-store/old.rs"}], ""),
        }
        outputs, asked, _ = self.run_main("pull_request", {"pull_request": {"number": 42}}, answers)
        self.assertEqual(asked, [p1, p2])
        self.assertEqual(
            outputs,
            {
                "rust": "true",
                "web": "false",
                "web_dist": "true",
                "postgres": "true",
                "release_check": "true",
                "apple": "false",
            },
        )

    def test_push_compare_truncation_and_api_errors_fail_closed(self):
        cmp_url = f"https://api.example.invalid/repos/o/r/compare/{BEFORE}...{SHA}"
        many = [{"filename": f"docs/f{i}.md"} for i in range(ci_changes.MAX_COMPARE_FILES)]
        outputs, _, log = self.run_main("push", {"before": BEFORE}, {cmp_url: ({"files": many}, "")})
        self.assertTrue(all(v == "true" for v in outputs.values()), outputs)
        self.assertIn("failed closed", log)

        outputs_err, _, _ = self.run_main("pull_request", {"pull_request": {"number": 7}}, {
            "https://api.example.invalid/repos/o/r/pulls/7/files?per_page=100": OSError("boom"),
        })
        self.assertTrue(all(v == "true" for v in outputs_err.values()), outputs_err)

        outputs_zero, _, _ = self.run_main("push", {"before": "0" * 40}, {})
        self.assertTrue(all(v == "true" for v in outputs_zero.values()), outputs_zero)

    def test_huge_or_truncated_pr_fails_closed(self):
        # PR whose webhook payload reports >= MAX_PR_FILES fails closed before paging.
        outputs_cap, asked_cap, log_cap = self.run_main(
            "pull_request",
            {"pull_request": {"number": 99, "changed_files": ci_changes.MAX_PR_FILES}},
            {},
        )
        self.assertEqual(asked_cap, [])
        self.assertTrue(all(v == "true" for v in outputs_cap.values()), outputs_cap)
        self.assertIn("failed closed", log_cap)

        # PR whose API response returns fewer entries than reported changed_files fails closed.
        url = "https://api.example.invalid/repos/o/r/pulls/100/files?per_page=100"
        outputs_short, _, log_short = self.run_main(
            "pull_request",
            {"pull_request": {"number": 100, "changed_files": 3}},
            {url: ([{"filename": "README.md"}], "")},
        )
        self.assertTrue(all(v == "true" for v in outputs_short.values()), outputs_short)
        self.assertIn("failed closed", log_short)

        # PR whose API pages hit MAX_PR_FILES without changed_files metadata also fails closed.
        url_huge = "https://api.example.invalid/repos/o/r/pulls/101/files?per_page=100"
        many_pr = [{"filename": f"docs/f{i}.md"} for i in range(ci_changes.MAX_PR_FILES)]
        outputs_huge, _, log_huge = self.run_main(
            "pull_request",
            {"pull_request": {"number": 101}},
            {url_huge: (many_pr, "")},
        )
        self.assertTrue(all(v == "true" for v in outputs_huge.values()), outputs_huge)
        self.assertIn("failed closed", log_huge)


if __name__ == "__main__":
    unittest.main()
