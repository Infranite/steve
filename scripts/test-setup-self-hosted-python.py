#!/usr/bin/env python3
"""Unit tests for `scripts/setup-self-hosted-python.sh`."""
from __future__ import annotations

import os
from pathlib import Path
import stat
import subprocess
import sys
import tempfile
import unittest

sys.dont_write_bytecode = True

SCRIPT = Path(__file__).with_name("setup-self-hosted-python.sh")


def _make_fake_python(path: Path, version: str) -> Path:
    path.parent.mkdir(parents=True, exist_ok=True)
    path.write_text(
        "#!/bin/sh\n"
        f"printf '%s\\n' '{version}'\n",
        encoding="utf-8",
    )
    path.chmod(path.stat().st_mode | stat.S_IXUSR | stat.S_IXGRP | stat.S_IXOTH)
    return path


class SetupSelfHostedPythonTests(unittest.TestCase):
    def _run_script(
        self,
        tmp: Path,
        *,
        extra_env: dict[str, str],
        path_dirs: list[Path],
    ) -> tuple[subprocess.CompletedProcess[str], Path, Path]:
        gh_path = tmp / "github_path"
        gh_path.write_text("", encoding="utf-8")
        gh_summary = tmp / "step_summary.md"
        runner_temp = tmp / "runner_temp"
        runner_temp.mkdir(exist_ok=True)

        base_path = ":".join([*(str(p) for p in path_dirs), "/usr/bin", "/bin"])
        env = {
            "PATH": base_path,
            "HOME": str(tmp),
            "RUNNER_TEMP": str(runner_temp),
            "GITHUB_PATH": str(gh_path),
            "GITHUB_STEP_SUMMARY": str(gh_summary),
            "STEVE_SELF_HOSTED_PYTHON_SEARCH_DIRS": "",
            **extra_env,
        }
        res = subprocess.run(
            ["/bin/sh", str(SCRIPT)],
            env=env,
            capture_output=True,
            text=True,
            check=False,
        )
        return res, gh_path, gh_summary

    def test_prefers_exact_python_3_13_over_newer_default_python3(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            tmp = Path(td)
            search_dir = tmp / "brew_bin"
            py313 = _make_fake_python(search_dir / "python3.13", "3.13.18")
            _make_fake_python(search_dir / "python3", "3.15.2")

            res, gh_path, gh_summary = self._run_script(
                tmp,
                extra_env={"STEVE_SELF_HOSTED_PYTHON_SEARCH_DIRS": str(search_dir)},
                path_dirs=[search_dir],
            )
            self.assertEqual(res.returncode, 0, res.stderr)
            self.assertNotIn("::warning::", res.stdout)
            self.assertIn("Python 3.13.18", res.stdout)
            self.assertIn("exact_3_13=1", res.stdout)
            self.assertIn("self-hosted-python:", gh_summary.read_text(encoding="utf-8"))

            added_dir = Path(gh_path.read_text(encoding="utf-8").strip())
            self.assertEqual((added_dir / "python3").resolve(), py313.resolve())
            self.assertEqual((added_dir / "python").resolve(), py313.resolve())

    def test_prefers_runner_tool_cache_3_13_when_prepopulated(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            tmp = Path(td)
            tool_cache = tmp / "toolcache"
            tc_py = _make_fake_python(tool_cache / "Python" / "3.13.17" / "arm64" / "bin" / "python3", "3.13.17")

            res, gh_path, _ = self._run_script(
                tmp,
                extra_env={"RUNNER_TOOL_CACHE": str(tool_cache)},
                path_dirs=[],
            )
            self.assertEqual(res.returncode, 0, res.stderr)
            self.assertIn("Python 3.13.17", res.stdout)
            added_dir = Path(gh_path.read_text(encoding="utf-8").strip())
            self.assertEqual((added_dir / "python3").resolve(), tc_py.resolve())

    def test_falls_back_to_newer_python_with_warning_when_3_13_absent(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            tmp = Path(td)
            bin_dir = tmp / "bin"
            py315 = _make_fake_python(bin_dir / "python3", "3.15.2")

            res, gh_path, _ = self._run_script(
                tmp,
                extra_env={"STEVE_SELF_HOSTED_PYTHON_SEARCH_DIRS": str(bin_dir)},
                path_dirs=[bin_dir],
            )
            self.assertEqual(res.returncode, 0, res.stderr)
            self.assertIn("::warning::Exact Python 3.13 not found", res.stdout)
            self.assertIn("exact_3_13=0", res.stdout)
            added_dir = Path(gh_path.read_text(encoding="utf-8").strip())
            self.assertEqual((added_dir / "python3").resolve(), py315.resolve())

    def test_rejects_python_older_than_3_13_including_apple_3_9(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            tmp = Path(td)
            bin_dir = tmp / "old_bin"
            _make_fake_python(bin_dir / "python3", "3.9.6")

            res, gh_path, _ = self._run_script(
                tmp,
                extra_env={"STEVE_SELF_HOSTED_PYTHON_SEARCH_DIRS": str(bin_dir)},
                path_dirs=[bin_dir],
            )
            self.assertEqual(res.returncode, 1)
            self.assertIn("No local Python >= 3.13 found", res.stderr)
            self.assertIn("brew install python@3.13", res.stderr)
            self.assertEqual(gh_path.read_text(encoding="utf-8").strip(), "")

    def test_explicit_override_preserves_venv_bin_dir_and_rejects_old_override(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            tmp = Path(td)
            venv_dir = tmp / "myvenv"
            (venv_dir / "pyvenv.cfg").parent.mkdir(parents=True, exist_ok=True)
            (venv_dir / "pyvenv.cfg").write_text("home = /opt/python\n", encoding="utf-8")
            venv_py = _make_fake_python(venv_dir / "bin" / "python3", "3.13.5")

            res, gh_path, _ = self._run_script(
                tmp,
                extra_env={"STEVE_SELF_HOSTED_PYTHON": str(venv_py)},
                path_dirs=[],
            )
            self.assertEqual(res.returncode, 0, res.stderr)
            self.assertEqual(Path(gh_path.read_text(encoding="utf-8").strip()), venv_dir / "bin")

            old_py = _make_fake_python(tmp / "old" / "python3", "3.11.9")
            bad_res, _, _ = self._run_script(
                tmp,
                extra_env={"STEVE_SELF_HOSTED_PYTHON": str(old_py)},
                path_dirs=[],
            )
            self.assertEqual(bad_res.returncode, 1)
            self.assertIn("STEVE_SELF_HOSTED_PYTHON=", bad_res.stderr)

    def test_works_with_real_host_python_interpreter(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            tmp = Path(td)
            res, gh_path, _ = self._run_script(
                tmp,
                extra_env={"STEVE_SELF_HOSTED_PYTHON": sys.executable},
                path_dirs=[],
            )
            self.assertEqual(res.returncode, 0, res.stderr)
            added_dir = Path(gh_path.read_text(encoding="utf-8").strip())
            probe = subprocess.run(
                [str(added_dir / "python3"), "-c", "import sys; print(sys.version_info[:2])"],
                capture_output=True,
                text=True,
                check=True,
            )
            self.assertEqual(probe.stdout.strip(), str(sys.version_info[:2]))


if __name__ == "__main__":
    unittest.main()
