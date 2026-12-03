#!/usr/bin/env python3
"""Unit tests for `scripts/free-hosted-macos-disk.py`."""
from __future__ import annotations

import importlib.util
import io
from pathlib import Path
import sys
import tempfile
import unittest

sys.dont_write_bytecode = True

SCRIPT = Path(__file__).with_name("free-hosted-macos-disk.py")
spec = importlib.util.spec_from_file_location("free_hosted_macos_disk", SCRIPT)
assert spec is not None and spec.loader is not None
mod = importlib.util.module_from_spec(spec)
sys.modules[spec.name] = mod
spec.loader.exec_module(mod)


def _touch(path: Path, data: bytes = b"x" * 16) -> Path:
    path.parent.mkdir(parents=True, exist_ok=True)
    path.write_bytes(data)
    return path


class FreeHostedMacosDiskTests(unittest.TestCase):
    def test_skips_when_not_hosted_macos(self) -> None:
        cases = [
            ("self-hosted macOS", "darwin", {"RUNNER_ENVIRONMENT": "self-hosted"}),
            ("developer macOS (unset)", "darwin", {}),
            ("hosted Linux", "linux", {"RUNNER_ENVIRONMENT": "github-hosted"}),
        ]
        for label, plat, env in cases:
            with self.subTest(label=label), tempfile.TemporaryDirectory() as tmp:
                root = Path(tmp)
                victim = _touch(root / "Applications" / "Xcode_26.3.app" / "Contents" / "blob")
                cmds: list[tuple[str, ...]] = []

                def fake_cmd(cmd, _timeout):
                    cmds.append(tuple(cmd))
                    return mod.CommandResult(0, "", "")

                out = io.StringIO()
                report = mod.free_hosted_macos_disk(
                    env=env,
                    platform_name=plat,
                    root=root,
                    run_cmd=fake_cmd,
                    out=out,
                )
                self.assertFalse(report.executed)
                self.assertEqual(cmds, [])
                self.assertTrue(victim.exists())
                self.assertIn("skipped", out.getvalue())

    def test_removes_unused_toolchains_and_protects_active_xcode_and_clt(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp).resolve()
            home = root / "Users" / "runner"
            apps = root / "Applications"
            summary_file = root / "step-summary.md"

            # Active Xcode 16.4 + default Xcode.app symlink + alias symlink + CLT.
            active_xcode = apps / "Xcode_16.4.app"
            _touch(active_xcode / "Contents" / "Developer" / "usr" / "bin" / "clang")
            (apps / "Xcode.app").symlink_to(active_xcode)
            (apps / "Xcode_16.4.0.app").symlink_to(active_xcode)
            clt = _touch(root / "Library" / "Developer" / "CommandLineTools" / "usr" / "bin" / "ld")
            keep_app = _touch(apps / "Safari.app" / "Contents" / "MacOS" / "Safari")

            # Unused Xcodes + version symlink.
            unused_26 = apps / "Xcode_26.3.app"
            _touch(unused_26 / "Contents" / "big.bin")
            (apps / "Xcode_26.3.0.app").symlink_to(unused_26)
            unused_161 = apps / "Xcode_16.1.app"
            _touch(unused_161 / "Contents" / "big.bin")

            # Simulators, Android, .NET, Java, Browsers, Homebrew cache.
            sim_img = _touch(root / "Library" / "Developer" / "CoreSimulator" / "Images" / "ios.dmg")
            sim_cache = _touch(home / "Library" / "Developer" / "CoreSimulator" / "Caches" / "cache.bin")
            android_home = home / "Library" / "Android" / "sdk"
            _touch(android_home / "ndk" / "27.3" / "lib.a")
            android_alt = root / "usr" / "local" / "lib" / "android"
            _touch(android_alt / "sdk" / "platform.jar")
            dotnet_sys = _touch(root / "usr" / "local" / "share" / "dotnet" / "sdk" / "9.0" / "bin")
            dotnet_usr = _touch(home / ".dotnet" / "tools" / "tool")
            jdk21 = _touch(root / "Library" / "Java" / "JavaVirtualMachines" / "temurin-21.jdk" / "bin" / "java")
            chrome = _touch(apps / "Google Chrome.app" / "Contents" / "MacOS" / "Chrome")
            firefox = _touch(apps / "Firefox.app" / "Contents" / "MacOS" / "firefox")
            brew_cache = _touch(home / "Library" / "Caches" / "Homebrew" / "downloads" / "pkg.tar.gz")

            cmds: list[tuple[str, ...]] = []
            free_gib = [20]

            def fake_cmd(cmd, _timeout):
                cmds.append(tuple(cmd))
                if cmd[:2] == ["xcode-select", "-p"]:
                    return mod.CommandResult(0, str(active_xcode / "Contents" / "Developer") + "\n", "")
                if cmd[0] == "df":
                    return mod.CommandResult(0, f"Filesystem Size Avail\n/dev/disk3 {free_gib[0]}Gi\n", "")
                if cmd[:2] == ["xcrun", "simctl"]:
                    free_gib[0] += 5
                    return mod.CommandResult(0, "", "")
                return mod.CommandResult(0, "", "")

            def fake_usage(_path):
                return mod.DiskSnapshot(
                    total_bytes=100 * mod.BYTES_PER_GIB,
                    used_bytes=(100 - free_gib[0]) * mod.BYTES_PER_GIB,
                    free_bytes=free_gib[0] * mod.BYTES_PER_GIB,
                )

            real_remover = mod._make_default_remover(root=root, home=home, run_cmd=fake_cmd)

            def counting_remover(path: Path, use_sudo: bool) -> tuple[bool, str]:
                ok, detail = real_remover(path, use_sudo)
                if ok:
                    free_gib[0] += 2
                return ok, detail

            env = {
                "RUNNER_ENVIRONMENT": "github-hosted",
                "ANDROID_HOME": str(android_home),
                "GITHUB_STEP_SUMMARY": str(summary_file),
            }
            out = io.StringIO()
            report = mod.free_hosted_macos_disk(
                env=env,
                platform_name="darwin",
                root=root,
                home=home,
                run_cmd=fake_cmd,
                disk_usage=fake_usage,
                remove_path=counting_remover,
                out=out,
            )

            self.assertTrue(report.executed)
            self.assertGreater(report.reclaimed_bytes, 0)

            # Protected assets remain intact.
            self.assertTrue(active_xcode.exists())
            self.assertTrue((apps / "Xcode.app").is_symlink())
            self.assertTrue((apps / "Xcode_16.4.0.app").is_symlink())
            self.assertTrue(clt.exists())
            self.assertTrue(keep_app.exists())

            # Unused bundles/SDKs/browsers/caches were removed.
            for gone in (
                unused_26,
                apps / "Xcode_26.3.0.app",
                unused_161,
                sim_img,
                sim_cache,
                android_home,
                android_alt,
                dotnet_sys,
                dotnet_usr,
                jdk21.parents[1],
                chrome.parents[2],
                firefox.parents[2],
                brew_cache.parents[1],
            ):
                self.assertFalse(gone.exists() or gone.is_symlink(), f"expected removed: {gone}")

            # `df -h` printed both before and after; `simctl` cleanup invoked; summary written.
            df_calls = [c for c in cmds if c and c[0] == "df"]
            self.assertEqual(len(df_calls), 2)
            self.assertIn(("xcrun", "simctl", "delete", "all"), cmds)
            self.assertIn(("xcrun", "simctl", "runtime", "delete", "all"), cmds)
            output_text = out.getvalue()
            self.assertIn("=== df -h (before hosted macOS cleanup) ===", output_text)
            self.assertIn("=== df -h (after hosted macOS cleanup) ===", output_text)
            self.assertIn("hosted-macos-disk: free", summary_file.read_text(encoding="utf-8"))

    def test_xcode_cleanup_fails_closed_when_xcode_select_fails(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp).resolve()
            home = root / "Users" / "runner"
            apps = root / "Applications"
            xcode_a = _touch(apps / "Xcode_16.4.app" / "Contents" / "a")
            xcode_b = _touch(apps / "Xcode_26.3.app" / "Contents" / "b")
            dotnet = _touch(root / "usr" / "local" / "share" / "dotnet" / "sdk")

            def fake_cmd(cmd, _timeout):
                if cmd[:2] == ["xcode-select", "-p"]:
                    return mod.CommandResult(1, "", "xcode-select: error: unable to get active developer directory")
                return mod.CommandResult(0, "", "")

            report = mod.free_hosted_macos_disk(
                env={"RUNNER_ENVIRONMENT": "github-hosted"},
                platform_name="darwin",
                root=root,
                home=home,
                run_cmd=fake_cmd,
                out=io.StringIO(),
            )
            self.assertTrue(report.executed)
            # Fail-closed: neither Xcode bundle is removed when xcode-select fails.
            self.assertTrue(xcode_a.exists())
            self.assertTrue(xcode_b.exists())
            # Other independent targets still clean cleanly.
            self.assertFalse(dotnet.exists())
            self.assertTrue(
                any(
                    o.category == "xcode" and o.status == mod.CleanupStatus.SKIPPED and "fail-closed" in o.detail
                    for o in report.outcomes
                )
            )

    def test_clt_active_still_protects_default_xcode_app_symlink_target(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp).resolve()
            home = root / "Users" / "runner"
            apps = root / "Applications"
            default_xcode = apps / "Xcode_16.4.app"
            _touch(default_xcode / "Contents" / "clang")
            (apps / "Xcode.app").symlink_to(default_xcode)
            extra_xcode = _touch(apps / "Xcode_26.2.app" / "Contents" / "clang")

            def fake_cmd(cmd, _timeout):
                if cmd[:2] == ["xcode-select", "-p"]:
                    return mod.CommandResult(0, "/Library/Developer/CommandLineTools\n", "")
                return mod.CommandResult(0, "", "")

            mod.free_hosted_macos_disk(
                env={"RUNNER_ENVIRONMENT": "github-hosted"},
                platform_name="darwin",
                root=root,
                home=home,
                run_cmd=fake_cmd,
                out=io.StringIO(),
            )
            self.assertTrue(default_xcode.exists())
            self.assertFalse(extra_xcode.exists())

    def test_dry_run_and_unsafe_android_env_paths_do_not_delete_files(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp).resolve()
            home = root / "Users" / "runner"
            home.mkdir(parents=True)
            keep_home_file = _touch(home / "keep.txt")
            extra_xcode = _touch(root / "Applications" / "Xcode_26.3.app" / "Contents" / "bin")

            def fake_cmd(cmd, _timeout):
                if cmd[:2] == ["xcode-select", "-p"]:
                    return mod.CommandResult(0, "/Library/Developer/CommandLineTools\n", "")
                return mod.CommandResult(0, "", "")

            # Dry run deletes nothing.
            dry_report = mod.free_hosted_macos_disk(
                env={"RUNNER_ENVIRONMENT": "github-hosted", "ANDROID_HOME": str(home)},
                platform_name="darwin",
                root=root,
                home=home,
                dry_run=True,
                run_cmd=fake_cmd,
                out=io.StringIO(),
            )
            self.assertTrue(dry_report.executed)
            self.assertTrue(dry_report.dry_run)
            self.assertTrue(extra_xcode.exists())
            self.assertTrue(keep_home_file.exists())

            # Real run rejects unsafe ANDROID_HOME pointing at HOME or non-android path.
            mod.free_hosted_macos_disk(
                env={
                    "RUNNER_ENVIRONMENT": "github-hosted",
                    "ANDROID_HOME": str(home),
                    "ANDROID_SDK_ROOT": str(root / "Users"),
                },
                platform_name="darwin",
                root=root,
                home=home,
                dry_run=False,
                run_cmd=fake_cmd,
                out=io.StringIO(),
            )
            self.assertTrue(keep_home_file.exists())
            self.assertFalse(extra_xcode.exists())

    def test_single_target_failure_does_not_abort_remaining_categories(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp).resolve()
            home = root / "Users" / "runner"
            locked_jdk = _touch(root / "Library" / "Java" / "JavaVirtualMachines" / "jdk-21.jdk" / "bin")
            chrome = _touch(root / "Applications" / "Google Chrome.app" / "Contents" / "Chrome")

            def fake_cmd(cmd, _timeout):
                if cmd[:2] == ["xcode-select", "-p"]:
                    return mod.CommandResult(0, "/Library/Developer/CommandLineTools\n", "")
                return mod.CommandResult(0, "", "")

            real_remover = mod._make_default_remover(root=root, home=home, run_cmd=fake_cmd)

            def flaky_remover(path: Path, use_sudo: bool) -> tuple[bool, str]:
                if "jdk-21.jdk" in str(path):
                    return False, "permission denied"
                return real_remover(path, use_sudo)

            report = mod.free_hosted_macos_disk(
                env={"RUNNER_ENVIRONMENT": "github-hosted"},
                platform_name="darwin",
                root=root,
                home=home,
                run_cmd=fake_cmd,
                remove_path=flaky_remover,
                out=io.StringIO(),
            )
            self.assertTrue(locked_jdk.exists())
            self.assertFalse(chrome.exists())
            self.assertTrue(
                any(o.category == "java" and o.status == mod.CleanupStatus.FAILED for o in report.outcomes)
            )
            self.assertTrue(
                any(o.category == "browsers" and o.status == mod.CleanupStatus.REMOVED for o in report.outcomes)
            )


if __name__ == "__main__":
    unittest.main()
