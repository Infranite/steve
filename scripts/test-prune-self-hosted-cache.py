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


if __name__ == "__main__":
    unittest.main()
