#!/usr/bin/env python3
"""Unit tests for `scripts/self-hosted-local-archive.py`."""
from __future__ import annotations

import contextlib
import errno
import importlib.util
import io
import os
from pathlib import Path
import sys
import tempfile
import unittest
from unittest.mock import patch

sys.dont_write_bytecode = True

SCRIPT = Path(__file__).with_name("self-hosted-local-archive.py")
spec = importlib.util.spec_from_file_location("self_hosted_local_archive", SCRIPT)
assert spec is not None and spec.loader is not None
local_archive = importlib.util.module_from_spec(spec)
sys.modules[spec.name] = local_archive
spec.loader.exec_module(local_archive)


class SelfHostedLocalArchiveTests(unittest.TestCase):
    def test_stage_and_locate_happy_path_and_run_isolation(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            tmp = Path(td)
            workspace = tmp / "ws"
            workspace.mkdir()
            src = tmp / "runner_temp" / "rust-test-archive.tar.zst"
            src.parent.mkdir(parents=True)
            src.write_bytes(b"archive-bytes")
            gh_env = tmp / "github_env"
            gh_env.write_text("", encoding="utf-8")

            with contextlib.redirect_stdout(io.StringIO()) as stage_out:
                rc = local_archive.main(
                    ["stage", "--src", str(src), "--workspace", str(workspace), "--run-id", "12345", "--run-attempt", "1"],
                    env={},
                )
            self.assertEqual(rc, 0)
            self.assertFalse(src.exists(), "stage must move the source archive")
            staged = workspace / local_archive.LOCAL_ARCHIVES_DIR / "run-12345-1.tar.zst"
            self.assertTrue(staged.is_file())
            self.assertEqual(staged.read_bytes(), b"archive-bytes")
            self.assertIn("self-hosted-local-archive stage:", stage_out.getvalue())

            with contextlib.redirect_stdout(io.StringIO()) as loc_out:
                rc_loc = local_archive.main(
                    [
                        "locate",
                        "--workspace",
                        str(workspace),
                        "--run-id",
                        "12345",
                        "--run-attempt",
                        "1",
                        "--github-env",
                        str(gh_env),
                    ],
                    env={},
                )
            self.assertEqual(rc_loc, 0)
            self.assertIn("self-hosted-local-archive locate:", loc_out.getvalue())
            env_lines = gh_env.read_text(encoding="utf-8").splitlines()
            self.assertEqual(env_lines, [f"ARCHIVE_FILE={staged.resolve()}"])

            # Different attempt or run_id must NOT match run-12345-1.tar.zst.
            for rid, att in (("12345", "2"), ("99999", "1")):
                with contextlib.redirect_stdout(io.StringIO()) as miss_out, contextlib.redirect_stderr(io.StringIO()):
                    rc_miss = local_archive.main(
                        ["locate", "--workspace", str(workspace), "--run-id", rid, "--run-attempt", att],
                        env={},
                    )
                self.assertEqual(rc_miss, 1)
                self.assertIn(local_archive.LOCAL_ARCHIVE_MISSING_MARKER, miss_out.getvalue())
                self.assertIn("reason=missing", miss_out.getvalue())

    def test_stage_falls_back_cleanly_on_exdev_cross_filesystem_move(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            tmp = Path(td)
            workspace = tmp / "ws"
            workspace.mkdir()
            src = tmp / "rust-test-archive.tar.zst"
            src.write_bytes(b"cross-fs-bytes")

            real_replace = os.replace
            calls = 0

            def fake_replace(s, d):
                nonlocal calls
                calls += 1
                if calls == 1:
                    raise OSError(errno.EXDEV, "Invalid cross-device link")
                return real_replace(s, d)

            with patch("os.replace", side_effect=fake_replace):
                res = local_archive.stage_archive(src=src, workspace=workspace, run_id="42", run_attempt="1")

            self.assertEqual(calls, 2)
            self.assertFalse(src.exists())
            self.assertEqual(res.dest.read_bytes(), b"cross-fs-bytes")
            archives_dir = workspace / local_archive.LOCAL_ARCHIVES_DIR
            leftover_tmps = [p.name for p in archives_dir.iterdir() if ".tmp." in p.name]
            self.assertEqual(leftover_tmps, [])

    def test_locate_empty_archive_emits_structured_missing_annotation(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            workspace = Path(td) / "ws"
            archives = workspace / local_archive.LOCAL_ARCHIVES_DIR
            archives.mkdir(parents=True)
            empty = archives / "run-77-1.tar.zst"
            empty.write_bytes(b"")

            with contextlib.redirect_stdout(io.StringIO()) as out, contextlib.redirect_stderr(io.StringIO()) as err:
                rc = local_archive.main(
                    ["locate", "--workspace", str(workspace), "--run-id", "77", "--run-attempt", "1"],
                    env={},
                )
            self.assertEqual(rc, 1)
            self.assertIn(f"::error title=Self-hosted local test archive missing::{local_archive.LOCAL_ARCHIVE_MISSING_MARKER}", out.getvalue())
            self.assertIn("reason=empty", out.getvalue())
            self.assertIn("empty", err.getvalue())

    def test_refuses_symlinks_and_invalid_identifiers(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            tmp = Path(td)
            outside = tmp / "outside"
            outside.mkdir()
            secret = outside / "secret.tar.zst"
            secret.write_bytes(b"outside-data")

            # Symlinked archives directory is refused on both stage and locate.
            ws1 = tmp / "ws_symlink_dir"
            ws1.mkdir()
            (ws1 / local_archive.LOCAL_ARCHIVES_DIR).symlink_to(outside)
            src = tmp / "src.tar.zst"
            src.write_bytes(b"src-data")
            with self.assertRaises(local_archive.LocalArchiveError) as ctx1:
                local_archive.stage_archive(src=src, workspace=ws1, run_id="1", run_attempt="1")
            self.assertEqual(ctx1.exception.reason, "symlink")
            with self.assertRaises(local_archive.LocalArchiveError) as ctx2:
                local_archive.locate_archive(workspace=ws1, run_id="1", run_attempt="1")
            self.assertEqual(ctx2.exception.reason, "symlink")

            # Symlinked archive file inside archives dir is refused.
            ws2 = tmp / "ws_symlink_file"
            archives2 = ws2 / local_archive.LOCAL_ARCHIVES_DIR
            archives2.mkdir(parents=True)
            (archives2 / "run-8-1.tar.zst").symlink_to(secret)
            with self.assertRaises(local_archive.LocalArchiveError) as ctx3:
                local_archive.locate_archive(workspace=ws2, run_id="8", run_attempt="1")
            self.assertEqual(ctx3.exception.reason, "symlink")

            # Invalid run_id / run_attempt fail closed.
            for bad_id, bad_att in (("0", "1"), ("../1", "1"), ("abc", "1"), ("1", "0"), ("1", "1a")):
                with self.assertRaises(local_archive.LocalArchiveError):
                    local_archive.archive_filename(bad_id, bad_att)


if __name__ == "__main__":
    unittest.main()
