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
            gh_output = tmp / "github_output"
            gh_output.write_text("", encoding="utf-8")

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
                        "--github-output",
                        str(gh_output),
                    ],
                    env={},
                )
            self.assertEqual(rc_loc, 0)
            self.assertIn("self-hosted-local-archive locate:", loc_out.getvalue())
            self.assertEqual(gh_env.read_text(encoding="utf-8").splitlines(), [f"ARCHIVE_FILE={staged.resolve()}"])
            self.assertEqual(gh_output.read_text(encoding="utf-8").splitlines(), ["status=found"])

            # Different attempt or run_id must NOT match run-12345-1.tar.zst and must write status=missing cleanly.
            for rid, att in (("12345", "2"), ("99999", "1")):
                miss_env = tmp / f"miss_env_{rid}_{att}"
                miss_output = tmp / f"miss_output_{rid}_{att}"
                with contextlib.redirect_stdout(io.StringIO()) as miss_out, contextlib.redirect_stderr(io.StringIO()) as miss_err:
                    rc_miss = local_archive.main(
                        [
                            "locate",
                            "--workspace",
                            str(workspace),
                            "--run-id",
                            rid,
                            "--run-attempt",
                            att,
                            "--github-env",
                            str(miss_env),
                            "--github-output",
                            str(miss_output),
                        ],
                        env={},
                    )
                self.assertEqual(rc_miss, 0)
                self.assertFalse(miss_env.exists())
                self.assertEqual(miss_output.read_text(encoding="utf-8").splitlines(), ["status=missing"])
                self.assertNotIn("::error", miss_out.getvalue() + miss_err.getvalue())
                self.assertNotIn("STEVE_SELF_HOSTED_LOCAL_ARCHIVE_MISSING", miss_out.getvalue() + miss_err.getvalue())
                self.assertIn("status=missing reason=missing", miss_err.getvalue())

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

    def test_locate_missing_dir_and_empty_archive_write_structured_missing_output(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            tmp = Path(td)
            workspace = tmp / "ws"
            workspace.mkdir()

            # Missing archives directory counts as missing local archive fallback.
            gh_env_dir = tmp / "env_dir"
            gh_out_dir = tmp / "out_dir"
            with contextlib.redirect_stdout(io.StringIO()) as out1, contextlib.redirect_stderr(io.StringIO()) as err1:
                rc1 = local_archive.main(
                    [
                        "locate",
                        "--workspace",
                        str(workspace),
                        "--run-id",
                        "77",
                        "--run-attempt",
                        "1",
                        "--github-env",
                        str(gh_env_dir),
                        "--github-output",
                        str(gh_out_dir),
                    ],
                    env={},
                )
            self.assertEqual(rc1, 0)
            self.assertFalse(gh_env_dir.exists())
            self.assertEqual(gh_out_dir.read_text(encoding="utf-8").splitlines(), ["status=missing"])
            self.assertNotIn("::error", out1.getvalue() + err1.getvalue())
            self.assertNotIn("STEVE_SELF_HOSTED_LOCAL_ARCHIVE_MISSING", out1.getvalue() + err1.getvalue())
            self.assertIn("reason=missing", err1.getvalue())

            # Empty 0-byte archive also writes status=missing cleanly.
            archives = workspace / local_archive.LOCAL_ARCHIVES_DIR
            archives.mkdir(parents=True)
            empty = archives / "run-77-1.tar.zst"
            empty.write_bytes(b"")
            gh_env_empty = tmp / "env_empty"
            gh_out_empty = tmp / "out_empty"

            with contextlib.redirect_stdout(io.StringIO()) as out2, contextlib.redirect_stderr(io.StringIO()) as err2:
                rc2 = local_archive.main(
                    [
                        "locate",
                        "--workspace",
                        str(workspace),
                        "--run-id",
                        "77",
                        "--run-attempt",
                        "1",
                        "--github-env",
                        str(gh_env_empty),
                        "--github-output",
                        str(gh_out_empty),
                    ],
                    env={},
                )
            self.assertEqual(rc2, 0)
            self.assertFalse(gh_env_empty.exists())
            self.assertEqual(gh_out_empty.read_text(encoding="utf-8").splitlines(), ["status=missing"])
            self.assertNotIn("::error", out2.getvalue() + err2.getvalue())
            self.assertNotIn("STEVE_SELF_HOSTED_LOCAL_ARCHIVE_MISSING", out2.getvalue() + err2.getvalue())
            self.assertIn("reason=empty", err2.getvalue())

    def test_refuses_symlinks_and_config_or_security_errors_fail_locate_directly(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            tmp = Path(td)
            outside = tmp / "outside"
            outside.mkdir()
            secret = outside / "secret.tar.zst"
            secret.write_bytes(b"outside-data")

            # Symlinked archives directory is refused on both stage and locate and exits 1 in CLI.
            ws1 = tmp / "ws_symlink_dir"
            ws1.mkdir()
            (ws1 / local_archive.LOCAL_ARCHIVES_DIR).symlink_to(outside)
            src = tmp / "src.tar.zst"
            src.write_bytes(b"src-data")
            with self.assertRaises(local_archive.LocalArchiveError) as ctx1:
                local_archive.stage_archive(src=src, workspace=ws1, run_id="1", run_attempt="1")
            self.assertEqual(ctx1.exception.reason, "symlink")

            gh_env_sym = tmp / "env_sym"
            gh_out_sym = tmp / "out_sym"
            with contextlib.redirect_stderr(io.StringIO()) as err_sym:
                rc_sym = local_archive.main(
                    [
                        "locate",
                        "--workspace",
                        str(ws1),
                        "--run-id",
                        "1",
                        "--run-attempt",
                        "1",
                        "--github-env",
                        str(gh_env_sym),
                        "--github-output",
                        str(gh_out_sym),
                    ],
                    env={},
                )
            self.assertEqual(rc_sym, 1)
            self.assertFalse(gh_env_sym.exists())
            self.assertFalse(gh_out_sym.exists())
            self.assertIn("(symlink)", err_sym.getvalue())

            # Symlinked archive file inside archives dir fails CLI directly.
            ws2 = tmp / "ws_symlink_file"
            archives2 = ws2 / local_archive.LOCAL_ARCHIVES_DIR
            archives2.mkdir(parents=True)
            (archives2 / "run-8-1.tar.zst").symlink_to(secret)
            gh_out_file_sym = tmp / "out_file_sym"
            with contextlib.redirect_stderr(io.StringIO()):
                rc_file_sym = local_archive.main(
                    [
                        "locate",
                        "--workspace",
                        str(ws2),
                        "--run-id",
                        "8",
                        "--run-attempt",
                        "1",
                        "--github-output",
                        str(gh_out_file_sym),
                    ],
                    env={},
                )
            self.assertEqual(rc_file_sym, 1)
            self.assertFalse(gh_out_file_sym.exists())

            # Directory instead of file at target archive path fails CLI directly (not_file).
            (archives2 / "run-9-1.tar.zst").mkdir()
            gh_out_not_file = tmp / "out_not_file"
            with contextlib.redirect_stderr(io.StringIO()) as err_nf:
                rc_nf = local_archive.main(
                    [
                        "locate",
                        "--workspace",
                        str(ws2),
                        "--run-id",
                        "9",
                        "--run-attempt",
                        "1",
                        "--github-output",
                        str(gh_out_not_file),
                    ],
                    env={},
                )
            self.assertEqual(rc_nf, 1)
            self.assertFalse(gh_out_not_file.exists())
            self.assertIn("(not_file)", err_nf.getvalue())

            # Missing workspace directory fails CLI directly (missing_workspace).
            gh_out_missing_ws = tmp / "out_missing_ws"
            with contextlib.redirect_stderr(io.StringIO()) as err_mws:
                rc_mws = local_archive.main(
                    [
                        "locate",
                        "--workspace",
                        str(tmp / "nonexistent-ws"),
                        "--run-id",
                        "10",
                        "--run-attempt",
                        "1",
                        "--github-output",
                        str(gh_out_missing_ws),
                    ],
                    env={},
                )
            self.assertEqual(rc_mws, 1)
            self.assertFalse(gh_out_missing_ws.exists())
            self.assertIn("(missing_workspace)", err_mws.getvalue())

            # Invalid run_id / run_attempt fail closed in helper and CLI.
            for bad_id, bad_att in (("0", "1"), ("../1", "1"), ("abc", "1"), ("1", "0"), ("1", "1a")):
                with self.assertRaises(local_archive.LocalArchiveError):
                    local_archive.archive_filename(bad_id, bad_att)
                gh_out_bad = tmp / "out_bad"
                with contextlib.redirect_stderr(io.StringIO()):
                    rc_bad = local_archive.main(
                        [
                            "locate",
                            "--workspace",
                            str(ws2),
                            "--run-id",
                            bad_id,
                            "--run-attempt",
                            bad_att,
                            "--github-output",
                            str(gh_out_bad),
                        ],
                        env={},
                    )
                self.assertEqual(rc_bad, 1)
                self.assertFalse(gh_out_bad.exists())


if __name__ == "__main__":
    unittest.main()
