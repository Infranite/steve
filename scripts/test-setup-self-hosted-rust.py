#!/usr/bin/env python3
"""Unit tests for `scripts/setup-self-hosted-rust.sh`."""
from __future__ import annotations

from pathlib import Path
import stat
import subprocess
import sys
import tempfile
import unittest

sys.dont_write_bytecode = True

SCRIPT = Path(__file__).with_name("setup-self-hosted-rust.sh")


def _make_fake_rustup(
    path: Path,
    *,
    installed_toolchains: tuple[str, ...] = ("1.99.1",),
    installed_components: tuple[str, ...] = ("rustc-aarch64-apple-darwin", "cargo-aarch64-apple-darwin"),
    fail_default: bool = False,
) -> Path:
    path.parent.mkdir(parents=True, exist_ok=True)
    tc_cases = "|".join(installed_toolchains) if installed_toolchains else "__none__"
    comp_lines = "\n".join(installed_components)
    fail_default_block = "exit 1\n" if fail_default else "exit 0\n"
    path.write_text(
        "#!/bin/sh\n"
        "set -eu\n"
        'if [ -n "${RUSTUP_LOG:-}" ]; then\n'
        '  printf "%s\\n" "$*" >> "$RUSTUP_LOG"\n'
        "fi\n"
        'cmd="${1:-}"\n'
        'case "$cmd" in\n'
        "  run)\n"
        '    tc="${2:-}"\n'
        f'    case "$tc" in\n'
        f"      {tc_cases}) exit 0 ;;\n"
        "      *) exit 1 ;;\n"
        "    esac\n"
        "    ;;\n"
        "  component)\n"
        '    sub="${2:-}"\n'
        '    if [ "$sub" = "list" ]; then\n'
        "      cat <<'EOF'\n"
        f"{comp_lines}\n"
        "EOF\n"
        "      exit 0\n"
        "    fi\n"
        "    exit 2\n"
        "    ;;\n"
        "  default)\n"
        f"    {fail_default_block}"
        "    ;;\n"
        "  *)\n"
        "    exit 2\n"
        "    ;;\n"
        "esac\n",
        encoding="utf-8",
    )
    path.chmod(path.stat().st_mode | stat.S_IXUSR | stat.S_IXGRP | stat.S_IXOTH)
    return path


class SetupSelfHostedRustTests(unittest.TestCase):
    def _run_script(
        self,
        tmp: Path,
        *,
        toolchain: str | None = "1.99.1",
        components: str | None = None,
        path_dirs: list[Path] | None = None,
        extra_env: dict[str, str] | None = None,
    ) -> tuple[subprocess.CompletedProcess[str], Path, Path, Path, Path]:
        gh_out = tmp / "github_output"
        gh_out.write_text("", encoding="utf-8")
        gh_env = tmp / "github_env"
        gh_env.write_text("", encoding="utf-8")
        gh_path = tmp / "github_path"
        gh_path.write_text("", encoding="utf-8")
        gh_summary = tmp / "step_summary.md"
        rustup_log = tmp / "rustup.log"

        path_str = ":".join([*(str(p) for p in (path_dirs or [])), "/usr/bin", "/bin"])
        env = {
            "PATH": path_str,
            "HOME": str(tmp / "empty_home"),
            "GITHUB_OUTPUT": str(gh_out),
            "GITHUB_ENV": str(gh_env),
            "GITHUB_PATH": str(gh_path),
            "GITHUB_STEP_SUMMARY": str(gh_summary),
            "RUSTUP_LOG": str(rustup_log),
        }
        if toolchain is not None:
            env["RUST_TOOLCHAIN"] = toolchain
        if components is not None:
            env["RUST_COMPONENTS"] = components
        if extra_env:
            env.update(extra_env)

        res = subprocess.run(
            ["/bin/sh", str(SCRIPT)],
            env=env,
            capture_output=True,
            text=True,
            check=False,
        )
        return res, gh_out, gh_env, gh_path, rustup_log

    def test_selects_installed_toolchain_locally_without_components(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            tmp = Path(td)
            bin_dir = tmp / "cargo_bin"
            _make_fake_rustup(bin_dir / "rustup")

            res, gh_out, gh_env, gh_path, log = self._run_script(tmp, path_dirs=[bin_dir])
            self.assertEqual(res.returncode, 0, res.stderr)
            self.assertIn("used_local=true", gh_out.read_text(encoding="utf-8"))
            self.assertIn("RUSTUP_TOOLCHAIN=1.99.1", gh_env.read_text(encoding="utf-8"))
            self.assertEqual(gh_path.read_text(encoding="utf-8").strip(), str(bin_dir))

            calls = log.read_text(encoding="utf-8").splitlines()
            self.assertEqual(calls, ["run 1.99.1 rustc --version", "default 1.99.1"])

    def test_accepts_installed_components_with_target_suffix_and_exact_name(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            tmp = Path(td)
            bin_dir = tmp / "cargo_bin"
            _make_fake_rustup(
                bin_dir / "rustup",
                installed_components=(
                    "rustc-aarch64-apple-darwin",
                    "rustfmt-aarch64-apple-darwin",
                    "clippy-aarch64-apple-darwin",
                    "rust-src",
                ),
            )

            res, gh_out, _, _, log = self._run_script(
                tmp,
                components="rustfmt, clippy, rust-src",
                path_dirs=[bin_dir],
            )
            self.assertEqual(res.returncode, 0, res.stderr)
            self.assertIn("used_local=true", gh_out.read_text(encoding="utf-8"))
            calls = log.read_text(encoding="utf-8").splitlines()
            self.assertIn("component list --toolchain 1.99.1 --installed", calls)
            self.assertIn("default 1.99.1", calls)

    def test_falls_back_when_required_component_missing_or_prefix_differs(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            tmp = Path(td)
            bin_dir = tmp / "cargo_bin"
            _make_fake_rustup(
                bin_dir / "rustup",
                installed_components=(
                    "rustc-aarch64-apple-darwin",
                    "rustfmt2-aarch64-apple-darwin",
                ),
            )

            res, gh_out, gh_env, gh_path, log = self._run_script(
                tmp,
                components="rustfmt",
                path_dirs=[bin_dir],
            )
            self.assertEqual(res.returncode, 0, res.stderr)
            self.assertIn("used_local=false", gh_out.read_text(encoding="utf-8"))
            self.assertEqual(gh_env.read_text(encoding="utf-8"), "")
            self.assertEqual(gh_path.read_text(encoding="utf-8"), "")
            calls = log.read_text(encoding="utf-8").splitlines()
            self.assertEqual(
                calls,
                ["run 1.99.1 rustc --version", "component list --toolchain 1.99.1 --installed"],
            )

    def test_falls_back_when_pinned_toolchain_missing(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            tmp = Path(td)
            bin_dir = tmp / "cargo_bin"
            _make_fake_rustup(bin_dir / "rustup", installed_toolchains=("1.98.0",))

            res, gh_out, gh_env, _, log = self._run_script(tmp, path_dirs=[bin_dir])
            self.assertEqual(res.returncode, 0, res.stderr)
            self.assertIn("used_local=false", gh_out.read_text(encoding="utf-8"))
            self.assertEqual(gh_env.read_text(encoding="utf-8"), "")
            self.assertEqual(log.read_text(encoding="utf-8").splitlines(), ["run 1.99.1 rustc --version"])

    def test_falls_back_when_rustup_missing(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            tmp = Path(td)
            res, gh_out, gh_env, _, log = self._run_script(tmp, path_dirs=[])
            self.assertEqual(res.returncode, 0, res.stderr)
            self.assertIn("used_local=false", gh_out.read_text(encoding="utf-8"))
            self.assertEqual(gh_env.read_text(encoding="utf-8"), "")
            self.assertFalse(log.exists())

    def test_discovers_rustup_under_cargo_home_when_not_on_path(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            tmp = Path(td)
            cargo_home = tmp / "custom_cargo"
            _make_fake_rustup(cargo_home / "bin" / "rustup")

            res, gh_out, gh_env, gh_path, _ = self._run_script(
                tmp,
                path_dirs=[],
                extra_env={"CARGO_HOME": str(cargo_home)},
            )
            self.assertEqual(res.returncode, 0, res.stderr)
            self.assertIn("used_local=true", gh_out.read_text(encoding="utf-8"))
            self.assertIn("RUSTUP_TOOLCHAIN=1.99.1", gh_env.read_text(encoding="utf-8"))
            self.assertEqual(gh_path.read_text(encoding="utf-8").strip(), str(cargo_home / "bin"))

    def test_falls_back_when_rustup_default_fails(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            tmp = Path(td)
            bin_dir = tmp / "cargo_bin"
            _make_fake_rustup(bin_dir / "rustup", fail_default=True)

            res, gh_out, gh_env, _, _ = self._run_script(tmp, path_dirs=[bin_dir])
            self.assertEqual(res.returncode, 0, res.stderr)
            self.assertIn("used_local=false", gh_out.read_text(encoding="utf-8"))
            self.assertEqual(gh_env.read_text(encoding="utf-8"), "")

    def test_rejects_empty_or_whitespace_toolchain(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            tmp = Path(td)
            for bad in ("", "1.99.1 bad", "1.99.1\nbad"):
                res, _, _, _, _ = self._run_script(tmp, toolchain=bad)
                self.assertNotEqual(res.returncode, 0)


if __name__ == "__main__":
    unittest.main()
