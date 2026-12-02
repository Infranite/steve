#!/usr/bin/env python3
"""Unit tests for `scripts/check-read-side-guard.py`."""
from __future__ import annotations

import importlib.util
from pathlib import Path
import subprocess
import sys
import tempfile
import unittest

SCRIPT = Path(__file__).with_name("check-read-side-guard.py")
spec = importlib.util.spec_from_file_location("check_read_side_guard", SCRIPT)
assert spec is not None and spec.loader is not None
guard = importlib.util.module_from_spec(spec)
sys.modules[spec.name] = guard
spec.loader.exec_module(guard)

REPO_ROOT = Path(__file__).resolve().parents[1]


def init_git_repo(root: Path) -> None:
    subprocess.run(["git", "init", "-q"], cwd=root, check=True)
    subprocess.run(["git", "config", "user.email", "test@example.invalid"], cwd=root, check=True)
    subprocess.run(["git", "config", "user.name", "Test"], cwd=root, check=True)


class ReadSideGuardTests(unittest.TestCase):
    def test_live_repository_passes_guard(self) -> None:
        ok, matches, err = guard.check_repo(REPO_ROOT)
        self.assertTrue(ok, f"matches={matches!r} err={err!r}")

    def test_allows_historical_files_and_rejects_new_tracked_or_untracked_files(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            init_git_repo(root)

            # Historical allowlisted file may contain retired literals.
            allowed = root / "docs/releases/0.2.98.md"
            allowed.parent.mkdir(parents=True, exist_ok=True)
            allowed.write_text("historical note mentioning " + "api/" + "state\n", encoding="utf-8")
            subprocess.run(["git", "add", "."], cwd=root, check=True)
            subprocess.run(["git", "commit", "-q", "-m", "init"], cwd=root, check=True)

            ok, matches, err = guard.check_repo(root)
            self.assertTrue(ok, f"expected allowlist to pass: matches={matches!r} err={err!r}")

            # Every retired literal in a non-allowlisted file (including new release notes) must fail.
            forbidden_samples = (
                ("docs/releases/0.99.0.md", "mentions " + "api/" + "state\n"),
                ("hub-rs/crates/demo/lib.rs", "let h = \"" + "x-steve-" + "cursor\";\n"),
                ("hub-rs/crates/demo/agg.rs", "fn " + "compute_" + "state() {}\n"),
                ("scripts/bad.py", "route = '/sta" + "te'\n"),
            )
            for rel_path, content in forbidden_samples:
                with self.subTest(path=rel_path):
                    target = root / rel_path
                    target.parent.mkdir(parents=True, exist_ok=True)
                    target.write_text(content, encoding="utf-8")
                    ok, matches, err = guard.check_repo(root)
                    self.assertFalse(ok, f"expected {rel_path} to fail read-side guard")
                    self.assertEqual(matches, [rel_path])
                    self.assertEqual(err, "")
                    target.unlink()


if __name__ == "__main__":
    unittest.main()
