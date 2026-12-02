#!/usr/bin/env python3
"""Unit and CLI tests for scripts/format-locales.py using synthetic fixtures only."""
from __future__ import annotations

import importlib.util
import json
import os
from pathlib import Path
import subprocess
import sys
import tempfile
import unittest

sys.dont_write_bytecode = True

SCRIPT = Path(__file__).with_name("format-locales.py")
spec = importlib.util.spec_from_file_location("format_locales", SCRIPT)
assert spec is not None and spec.loader is not None
fmt = importlib.util.module_from_spec(spec)
sys.modules[spec.name] = fmt
spec.loader.exec_module(fmt)


def _run_cli(*args: str) -> subprocess.CompletedProcess[str]:
    return subprocess.run(
        [sys.executable, str(SCRIPT), *args],
        capture_output=True,
        text=True,
        check=False,
    )


def _make_crate_locale(root: Path, crate: str, locale: str, content: bytes | str) -> Path:
    path = root / "hub-rs" / "crates" / crate / "locales" / f"{locale}.json"
    path.parent.mkdir(parents=True, exist_ok=True)
    if isinstance(content, bytes):
        path.write_bytes(content)
    else:
        path.write_bytes(content.encode("utf-8"))
    return path


class FormatLocalesTests(unittest.TestCase):
    def test_sorts_keys_preserves_utf8_and_is_idempotent(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            zh = _make_crate_locale(
                root,
                "steve-demo",
                "zh-CN",
                '{\n  "demo.z": "\\u52a0\\u8f7d",\n  "demo.a": "第一项：%{name}"\n}\n',
            )
            en = _make_crate_locale(
                root,
                "steve-demo",
                "en",
                '{\n  "demo.z": "Load",\n  "demo.a": "First: %{name}"\n}\n',
            )
            # Fixture JSON outside hub-rs/crates/*/locales/*.json must be ignored by discovery.
            fixture = root / "hub-rs/crates/steve-demo/tests/fixtures/unsorted.json"
            fixture.parent.mkdir(parents=True, exist_ok=True)
            fixture.write_text('{"z": "1", "a": "2"}\n', encoding="utf-8")

            check_before = _run_cli("--check", "--root", str(root))
            self.assertEqual(check_before.returncode, fmt.EXIT_CHECK_FAILED)
            self.assertIn("keys out of order ('demo.z' precedes 'demo.a')", check_before.stderr)
            self.assertIn(fmt.FIX_COMMAND, check_before.stderr)

            run_fmt = _run_cli("--root", str(root))
            self.assertEqual(run_fmt.returncode, fmt.EXIT_OK, run_fmt.stderr)
            self.assertIn("Formatted 2 of 2", run_fmt.stdout)

            expected_zh = '{\n  "demo.a": "第一项：%{name}",\n  "demo.z": "加载"\n}\n'
            expected_en = '{\n  "demo.a": "First: %{name}",\n  "demo.z": "Load"\n}\n'
            self.assertEqual(zh.read_bytes(), expected_zh.encode("utf-8"))
            self.assertEqual(en.read_bytes(), expected_en.encode("utf-8"))
            self.assertEqual(fixture.read_text(encoding="utf-8"), '{"z": "1", "a": "2"}\n')

            # Second run must not rewrite files or bump mtimes.
            old_mtime = zh.stat().st_mtime_ns - 10_000_000_000
            os.utime(zh, ns=(old_mtime, old_mtime))
            run_again = _run_cli("--root", str(root))
            self.assertEqual(run_again.returncode, fmt.EXIT_OK, run_again.stderr)
            self.assertIn("already formatted", run_again.stdout)
            self.assertEqual(zh.stat().st_mtime_ns, old_mtime)

            check_after = _run_cli("--check", "--root", str(root))
            self.assertEqual(check_after.returncode, fmt.EXIT_OK, check_after.stderr)
            self.assertIn("OK: 2 locale JSON file(s)", check_after.stdout)

    def test_check_detects_non_canonical_formatting_when_keys_are_sorted(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            cases = [
                ("crlf", b'{\r\n  "a": "1",\r\n  "b": "2"\r\n}\r\n', "CRLF"),
                ("no-newline", b'{\n  "a": "1",\n  "b": "2"\n}', "missing trailing newline"),
                ("extra-newline", b'{\n  "a": "1",\n  "b": "2"\n}\n\n', "extra trailing blank"),
                ("compact", b'{"a":"1","b":"2"}\n', "non-canonical JSON formatting"),
                ("unicode-esc", b'{\n  "a": "\\u52a0\\u8f7d"\n}\n', "non-canonical JSON formatting"),
            ]
            for label, payload, expected_hint in cases:
                with self.subTest(case=label):
                    p = root / f"{label}.json"
                    p.write_bytes(payload)
                    res = fmt.process_file(p, check=True)
                    self.assertIsNotNone(res.issue)
                    assert res.issue is not None
                    self.assertEqual(res.issue.kind, fmt.IssueKind.UNFORMATTED)
                    self.assertIn(expected_hint, res.issue.message)

                    # Formatting fixes every non-canonical case.
                    fixed = fmt.process_file(p, check=False)
                    self.assertIsNone(fixed.issue)
                    self.assertTrue(fixed.changed)
                    self.assertIsNone(fmt.process_file(p, check=True).issue)

    def test_rejects_duplicate_keys_in_check_and_format_modes(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            p = Path(tmp) / "dup.json"
            original = b'{\n  "demo.a": "first",\n  "demo.a": "second"\n}\n'
            p.write_bytes(original)

            for check in (True, False):
                res = fmt.process_file(p, check=check)
                self.assertIsNotNone(res.issue)
                assert res.issue is not None
                self.assertEqual(res.issue.kind, fmt.IssueKind.DUPLICATE_KEY)
                self.assertIn("'demo.a'", res.issue.message)
                # File must remain untouched so duplicate values are never silently lost.
                self.assertEqual(p.read_bytes(), original)

            cli = _run_cli("--check", str(p))
            self.assertEqual(cli.returncode, fmt.EXIT_CHECK_FAILED)
            self.assertNotIn(fmt.FIX_COMMAND, cli.stderr)

    def test_rejects_invalid_json_root_values_utf8_and_missing_path(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)

            bad_utf8 = root / "bad_utf8.json"
            bad_utf8.write_bytes(b"\xff\xfe")
            res = fmt.process_file(bad_utf8, check=True)
            assert res.issue is not None
            self.assertEqual(res.issue.kind, fmt.IssueKind.INVALID_UTF8)

            bad_json = root / "bad_json.json"
            bad_json.write_text('{"a": "1",}\n', encoding="utf-8")
            res = fmt.process_file(bad_json, check=True)
            assert res.issue is not None
            self.assertEqual(res.issue.kind, fmt.IssueKind.INVALID_JSON)

            bad_root = root / "array.json"
            bad_root.write_text('["a", "b"]\n', encoding="utf-8")
            res = fmt.process_file(bad_root, check=True)
            assert res.issue is not None
            self.assertEqual(res.issue.kind, fmt.IssueKind.INVALID_ROOT)

            for name, body in [
                ("nested", '{"a": {"b": "1"}}\n'),
                ("number", '{"a": 42}\n'),
                ("null", '{"a": null}\n'),
                ("bool", '{"a": true}\n'),
            ]:
                with self.subTest(value_kind=name):
                    p = root / f"{name}.json"
                    p.write_text(body, encoding="utf-8")
                    res = fmt.process_file(p, check=True)
                    assert res.issue is not None
                    self.assertEqual(res.issue.kind, fmt.IssueKind.INVALID_VALUE)

            missing = root / "does-not-exist.json"
            res = fmt.process_file(missing, check=True)
            assert res.issue is not None
            self.assertEqual(res.issue.kind, fmt.IssueKind.IO_ERROR)

    def test_empty_discovery_fails_closed(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            cli = _run_cli("--check", "--root", tmp)
            self.assertEqual(cli.returncode, fmt.EXIT_NO_FILES)
            self.assertIn("no locale JSON files found", cli.stderr)

    def test_empty_object_formats_canonically(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            p = Path(tmp) / "empty.json"
            p.write_bytes(b"{}")
            res = fmt.process_file(p, check=False)
            self.assertIsNone(res.issue)
            self.assertTrue(res.changed)
            self.assertEqual(p.read_bytes(), b"{}\n")
            self.assertIsNone(fmt.process_file(p, check=True).issue)

    def test_explicit_file_arguments_work_independently(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            a = _make_crate_locale(root, "steve-a", "en", '{"a.b": "2", "a.a": "1"}\n')
            b = _make_crate_locale(root, "steve-b", "en", '{"b.b": "2", "b.a": "1"}\n')

            cli = _run_cli(str(a))
            self.assertEqual(cli.returncode, fmt.EXIT_OK, cli.stderr)
            self.assertEqual(json.loads(a.read_text(encoding="utf-8")), {"a.a": "1", "a.b": "2"})
            self.assertIsNone(fmt.process_file(a, check=True).issue)
            # File b was not passed, so it stays unsorted.
            b_res = fmt.process_file(b, check=True)
            assert b_res.issue is not None
            self.assertEqual(b_res.issue.kind, fmt.IssueKind.UNSORTED_KEYS)

    def test_merge_locale_maps_covers_all_three_way_cases(self) -> None:
        base = {
            "k.unchanged": "v0",
            "k.ours_edit": "v0",
            "k.theirs_edit": "v0",
            "k.both_same_edit": "v0",
            "k.both_diff_edit": "v0",
            "k.ours_delete": "v0",
            "k.theirs_delete": "v0",
            "k.both_delete": "v0",
            "k.delete_vs_edit": "v0",
        }
        ours = {
            "k.unchanged": "v0",
            "k.ours_edit": "ours",
            "k.theirs_edit": "v0",
            "k.both_same_edit": "same",
            "k.both_diff_edit": "ours",
            "k.theirs_delete": "v0",
            "k.delete_vs_edit": "ours",
            "k.ours_add": "added-ours",
            "k.both_same_add": "same-add",
            "k.both_diff_add": "ours-add",
        }
        theirs = {
            "k.unchanged": "v0",
            "k.ours_edit": "v0",
            "k.theirs_edit": "theirs",
            "k.both_same_edit": "same",
            "k.both_diff_edit": "theirs",
            "k.ours_delete": "v0",
            "k.theirs_add": "added-theirs",
            "k.both_same_add": "same-add",
            "k.both_diff_add": "theirs-add",
        }
        merged, conflicts = fmt.merge_locale_maps(base, ours, theirs)
        self.assertEqual(conflicts, ["k.both_diff_add", "k.both_diff_edit", "k.delete_vs_edit"])
        self.assertEqual(
            merged,
            {
                "k.both_same_add": "same-add",
                "k.both_same_edit": "same",
                "k.ours_add": "added-ours",
                "k.ours_edit": "ours",
                "k.theirs_add": "added-theirs",
                "k.theirs_edit": "theirs",
                "k.unchanged": "v0",
            },
        )

    def test_resolve_conflicts_merges_unsorted_pr_rebase_and_fails_closed_on_true_conflict(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            repo = Path(tmp)

            def git(*args: str, check: bool = True, extra_env: dict[str, str] | None = None) -> subprocess.CompletedProcess[str]:
                env = os.environ.copy()
                if extra_env:
                    env.update(extra_env)
                return subprocess.run(
                    ["git", "-C", str(repo), *args],
                    capture_output=True,
                    text=True,
                    check=check,
                    env=env,
                )

            git("init", "-b", "main")
            git("config", "user.email", "test@example.com")
            git("config", "user.name", "Test")

            en = _make_crate_locale(
                repo,
                "steve-demo",
                "en",
                json.dumps(
                    {
                        "demo.z": "Z",
                        "demo.m": "M",
                        "demo.a": "A",
                        "demo.drop": "Drop",
                    },
                    indent=2,
                )
                + "\n",
            )
            git("add", ".")
            git("commit", "-m", "base unsorted")

            # Clean PR branch: edits demo.m, deletes demo.drop, appends demo.pr_new.
            git("switch", "-c", "feat/clean")
            en.write_text(
                json.dumps(
                    {
                        "demo.z": "Z",
                        "demo.m": "M-pr",
                        "demo.a": "A",
                        "demo.pr_new": "PR",
                    },
                    indent=2,
                )
                + "\n",
                encoding="utf-8",
            )
            git("commit", "-am", "feat: clean pr")

            # Conflicting PR branch: edits demo.a divergently from main.
            git("switch", "-c", "feat/true-conflict", "main")
            en.write_text(
                json.dumps(
                    {
                        "demo.z": "Z",
                        "demo.m": "M",
                        "demo.a": "A-pr",
                        "demo.drop": "Drop",
                    },
                    indent=2,
                )
                + "\n",
                encoding="utf-8",
            )
            git("commit", "-am", "feat: conflicting pr")

            # Main sorts keys, edits demo.a, and adds demo.main_new.
            git("switch", "main")
            en.write_text(
                json.dumps(
                    {
                        "demo.a": "A-main",
                        "demo.drop": "Drop",
                        "demo.m": "M",
                        "demo.main_new": "Main",
                        "demo.z": "Z",
                    },
                    indent=2,
                    sort_keys=True,
                )
                + "\n",
                encoding="utf-8",
            )
            git("commit", "-am", "chore: sort locales and add main key")

            # 0) No conflicts -> exits 0 cleanly.
            noop = _run_cli("--resolve-conflicts", "--root", str(repo))
            self.assertEqual(noop.returncode, fmt.EXIT_OK, noop.stderr)
            self.assertIn("No conflicted locale JSON files", noop.stdout)

            # 1) Rebase feat/clean onto sorted main -> git conflicts, --resolve-conflicts resolves cleanly.
            git("switch", "feat/clean")
            rb = git("rebase", "main", check=False)
            self.assertNotEqual(rb.returncode, 0)

            res = _run_cli("--resolve-conflicts", "--root", str(repo))
            self.assertEqual(res.returncode, fmt.EXIT_OK, res.stderr)
            self.assertIn("Resolved 1 conflicted locale JSON file(s)", res.stdout)

            chk = _run_cli("--check", "--root", str(repo))
            self.assertEqual(chk.returncode, fmt.EXIT_OK, chk.stderr)
            self.assertEqual(
                json.loads(en.read_text(encoding="utf-8")),
                {
                    "demo.a": "A-main",
                    "demo.m": "M-pr",
                    "demo.main_new": "Main",
                    "demo.pr_new": "PR",
                    "demo.z": "Z",
                },
            )
            git("add", "hub-rs/crates/steve-demo/locales/en.json")
            git("rebase", "--continue", extra_env={"GIT_EDITOR": "true"})

            # 2) Rebase feat/true-conflict onto main -> fails closed and leaves conflict markers untouched.
            git("switch", "feat/true-conflict")
            rb2 = git("rebase", "main", check=False)
            self.assertNotEqual(rb2.returncode, 0)
            before_bytes = en.read_bytes()

            res2 = _run_cli("--resolve-conflicts", "--root", str(repo))
            self.assertEqual(res2.returncode, fmt.EXIT_CHECK_FAILED)
            self.assertIn("'demo.a'", res2.stderr)
            self.assertEqual(en.read_bytes(), before_bytes)
            git("rebase", "--abort")


if __name__ == "__main__":
    unittest.main()
