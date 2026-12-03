#!/usr/bin/env python3
"""Unit tests for scripts/prune-self-hosted-cache.py."""
from __future__ import annotations

import importlib.util
import os
from pathlib import Path
import sys
import tempfile
import unittest

sys.dont_write_bytecode = True

SCRIPT = Path(__file__).with_name("prune-self-hosted-cache.py")
spec = importlib.util.spec_from_file_location("prune_self_hosted_cache", SCRIPT)
assert spec is not None and spec.loader is not None
prune = importlib.util.module_from_spec(spec)
sys.modules[spec.name] = prune
spec.loader.exec_module(prune)


def write_bytes(path: Path, size: int) -> None:
    path.parent.mkdir(parents=True, exist_ok=True)
    path.write_bytes(b"x" * size)


class PruneSelfHostedCacheTests(unittest.TestCase):
    def test_removes_ephemeral_artifacts_and_keeps_caches_under_limit(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            workspace = Path(tmp) / "ws"
            checkout = workspace / "repo"
            write_bytes(checkout / "rust-test-archive.tar.zst", 500)
            write_bytes(checkout / "release-restic" / "restic", 400)
            write_bytes(checkout / "web" / "dist" / "index.html", 200)
            write_bytes(checkout / "hub-rs" / "target" / "debug" / "bin", 600)
            write_bytes(checkout / "src" / "keep.rs", 100)
            write_bytes(workspace / "cargo-target-ci" / "deps" / "lib.rlib", 1000)

            report = prune.prune_workspace(
                checkout=checkout,
                workspace=workspace,
                limit_bytes=10_000,
            )
            self.assertEqual(
                set(report.removed_ephemeral),
                {"rust-test-archive.tar.zst", "release-restic", "web/dist", "hub-rs/target"},
            )
            self.assertEqual(report.pruned_caches, ())
            self.assertFalse((checkout / "rust-test-archive.tar.zst").exists())
            self.assertFalse((checkout / "release-restic").exists())
            self.assertFalse((checkout / "web" / "dist").exists())
            self.assertFalse((checkout / "hub-rs" / "target").exists())
            self.assertTrue((checkout / "src" / "keep.rs").exists())
            self.assertTrue((workspace / "cargo-target-ci" / "deps" / "lib.rlib").exists())

    def test_prunes_oldest_persistent_cache_first_when_over_limit(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            workspace = Path(tmp) / "ws"
            checkout = workspace / "repo"
            checkout.mkdir(parents=True)
            old_cache = workspace / "cargo-target-release"
            new_cache = workspace / "cargo-target-ci"
            write_bytes(old_cache / "blob", 3000)
            write_bytes(new_cache / "blob", 3000)
            os.utime(old_cache, (1000, 1000))
            os.utime(new_cache, (2000, 2000))

            report = prune.prune_workspace(
                checkout=checkout,
                workspace=workspace,
                limit_bytes=4000,
            )
            self.assertEqual(report.pruned_caches, ("cargo-target-release",))
            self.assertFalse(old_cache.exists())
            self.assertTrue(new_cache.exists())
            self.assertLessEqual(report.bytes_after_prune, 4000)

    def test_prunes_all_caches_if_still_over_limit(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            workspace = Path(tmp) / "ws"
            checkout = workspace / "repo"
            checkout.mkdir(parents=True)
            write_bytes(workspace / "cargo-target-release" / "blob", 3000)
            write_bytes(workspace / "cargo-target-ci" / "blob", 3000)

            report = prune.prune_workspace(
                checkout=checkout,
                workspace=workspace,
                limit_bytes=500,
            )
            self.assertEqual(set(report.pruned_caches), {"cargo-target-release", "cargo-target-ci"})
            self.assertFalse((workspace / "cargo-target-release").exists())
            self.assertFalse((workspace / "cargo-target-ci").exists())

    def test_refuses_symlink_escapes_outside_workspace_and_checkout(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            outside = root / "outside-secret"
            write_bytes(outside / "important.dat", 5000)

            workspace = root / "ws"
            checkout = workspace / "repo"
            checkout.mkdir(parents=True)

            # Symlinked persistent cache pointing outside must NEVER be followed or removed.
            (workspace / "cargo-target-escape").symlink_to(outside)
            # Symlinked parent dir inside checkout pointing outside must not delete targets outside.
            (checkout / "hub-rs").symlink_to(outside)

            report = prune.prune_workspace(
                checkout=checkout,
                workspace=workspace,
                limit_bytes=10,
            )
            self.assertEqual(report.pruned_caches, ())
            self.assertTrue((outside / "important.dat").exists())

    def test_prunes_expired_and_explicit_local_archives_while_protecting_kept(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            workspace = Path(td) / "ws"
            checkout = workspace / "repo"
            checkout.mkdir(parents=True)
            archives = workspace / prune.LOCAL_ARCHIVES_DIR
            expired = archives / "run-100-1.tar.zst"
            fresh = archives / "run-101-1.tar.zst"
            kept_old = archives / "run-102-1.tar.zst"
            finished = archives / "run-103-1.tar.zst"
            tmp_stale = archives / ".run-104-1.tar.zst.tmp.99"
            tmp_fresh = archives / ".run-105-1.tar.zst.tmp.100"

            for path in (expired, fresh, kept_old, finished, tmp_stale, tmp_fresh):
                write_bytes(path, 500)

            now = 10_000.0
            os.utime(expired, (now - prune.LOCAL_ARCHIVE_MAX_AGE_SECONDS - 10, now - prune.LOCAL_ARCHIVE_MAX_AGE_SECONDS - 10))
            os.utime(kept_old, (now - prune.LOCAL_ARCHIVE_MAX_AGE_SECONDS - 10, now - prune.LOCAL_ARCHIVE_MAX_AGE_SECONDS - 10))
            os.utime(fresh, (now - 60, now - 60))
            os.utime(finished, (now - 60, now - 60))
            os.utime(tmp_stale, (now - prune.LOCAL_ARCHIVE_TMP_MAX_AGE_SECONDS - 10, now - prune.LOCAL_ARCHIVE_TMP_MAX_AGE_SECONDS - 10))
            os.utime(tmp_fresh, (now - 10, now - 10))

            report = prune.prune_workspace(
                checkout=checkout,
                workspace=workspace,
                limit_bytes=100_000,
                keep_local_archive="run-102-1.tar.zst",
                remove_local_archive="run-103-1.tar.zst",
                now=now,
            )
            self.assertEqual(
                set(report.removed_local_archives),
                {"run-100-1.tar.zst", "run-103-1.tar.zst", ".run-104-1.tar.zst.tmp.99"},
            )
            self.assertFalse(expired.exists())
            self.assertFalse(finished.exists())
            self.assertFalse(tmp_stale.exists())
            self.assertTrue(tmp_fresh.exists(), "in-flight .tmp. staging file younger than max age is preserved")
            self.assertTrue(fresh.exists(), "non-expired archive from another active run is kept under cap")
            self.assertTrue(kept_old.exists(), "--keep-local-archive protects current run archive")

    def test_disk_cap_evicts_persistent_caches_before_unkept_local_archives(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            workspace = Path(td) / "ws"
            checkout = workspace / "repo"
            checkout.mkdir(parents=True)
            archives = workspace / prune.LOCAL_ARCHIVES_DIR
            older_unkept = archives / "run-200-1.tar.zst"
            newer_unkept = archives / "run-201-1.tar.zst"
            kept = archives / "run-202-1.tar.zst"
            tmp_fresh = archives / ".run-203-1.tar.zst.tmp.77"
            older_cache = workspace / "cargo-target-release"
            newer_cache = workspace / "cargo-target-ci"

            write_bytes(older_unkept, 2000)
            write_bytes(newer_unkept, 2000)
            write_bytes(kept, 1000)
            write_bytes(tmp_fresh, 500)
            write_bytes(older_cache / "blob", 3000)
            write_bytes(newer_cache / "blob", 3000)

            now = 20_000.0
            os.utime(older_unkept, (now - 300, now - 300))
            os.utime(newer_unkept, (now - 100, now - 100))
            os.utime(kept, (now - 50, now - 50))
            os.utime(tmp_fresh, (now - 10, now - 10))
            os.utime(older_cache, (now - 400, now - 400))
            os.utime(newer_cache, (now - 200, now - 200))

            # Total is 11500 bytes; cap at 8500 prunes only older cargo-target-release (3000 bytes -> 8500)
            # WITHOUT touching any active (<2h) local archives or fresh .tmp. files.
            report_cache_only = prune.prune_workspace(
                checkout=checkout,
                workspace=workspace,
                limit_bytes=8500,
                keep_local_archive="run-202-1.tar.zst",
                now=now,
            )
            self.assertEqual(report_cache_only.pruned_caches, ("cargo-target-release",))
            self.assertEqual(report_cache_only.removed_local_archives, ())
            self.assertFalse(older_cache.exists())
            self.assertTrue(newer_cache.exists())
            self.assertTrue(older_unkept.exists())
            self.assertTrue(newer_unkept.exists())
            self.assertTrue(kept.exists())
            self.assertTrue(tmp_fresh.exists())

            # Remaining total is 8500; cap at 3500 empties remaining cargo-target-ci (3000 -> 5500),
            # then falls back to evicting older_unkept (2000 -> 3500) while still preserving newer_unkept, kept, and tmp_fresh.
            report_fallback = prune.prune_workspace(
                checkout=checkout,
                workspace=workspace,
                limit_bytes=3500,
                keep_local_archive="run-202-1.tar.zst",
                now=now,
            )
            self.assertEqual(report_fallback.pruned_caches, ("cargo-target-ci",))
            self.assertEqual(report_fallback.removed_local_archives, ("run-200-1.tar.zst",))
            self.assertFalse(newer_cache.exists())
            self.assertFalse(older_unkept.exists())
            self.assertTrue(newer_unkept.exists())
            self.assertTrue(kept.exists())
            self.assertTrue(tmp_fresh.exists())

    def test_refuses_symlinks_inside_local_archives_dir(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            root = Path(td)
            outside = root / "outside"
            write_bytes(outside / "keep.dat", 5000)

            workspace = root / "ws"
            checkout = workspace / "repo"
            checkout.mkdir(parents=True)
            archives = workspace / prune.LOCAL_ARCHIVES_DIR
            archives.mkdir(parents=True)
            (archives / "run-1-1.tar.zst").symlink_to(outside / "keep.dat")

            report = prune.prune_workspace(
                checkout=checkout,
                workspace=workspace,
                limit_bytes=10,
                remove_local_archive="run-1-1.tar.zst",
                now=999_999.0,
            )
            self.assertEqual(report.removed_local_archives, ())
            self.assertTrue((outside / "keep.dat").exists())


if __name__ == "__main__":
    unittest.main()
