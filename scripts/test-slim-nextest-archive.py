#!/usr/bin/env python3
"""Unit tests for `scripts/slim-nextest-archive.py`."""
from __future__ import annotations

import importlib.util
import io
import os
from pathlib import Path
import subprocess
import sys
import tarfile
import tempfile
import unittest

SCRIPT = Path(__file__).with_name("slim-nextest-archive.py")
spec = importlib.util.spec_from_file_location("slim_nextest_archive", SCRIPT)
assert spec is not None and spec.loader is not None
slim = importlib.util.module_from_spec(spec)
sys.modules[spec.name] = slim
spec.loader.exec_module(slim)


def make_tar_zst(dest: Path, entries: list[tuple[str, bytes | str, int]]) -> None:
    """Create a `.tar.zst` with `(path, bytes_or_symlink_target, mode)` entries."""
    enc = subprocess.Popen(
        ["zstd", "-q", "-1", "-o", str(dest)],
        stdin=subprocess.PIPE,
        stderr=subprocess.PIPE,
    )
    assert enc.stdin is not None
    with tarfile.open(fileobj=enc.stdin, mode="w|", format=tarfile.PAX_FORMAT) as tf:
        for name, payload, mode in entries:
            info = tarfile.TarInfo(name=name)
            info.mode = mode
            if isinstance(payload, str):
                info.type = tarfile.SYMTYPE
                info.linkname = payload
                tf.addfile(info)
            else:
                info.size = len(payload)
                tf.addfile(info, io.BytesIO(payload))
    enc.stdin.close()
    if enc.stderr is not None:
        enc.stderr.read()
        enc.stderr.close()
    assert enc.wait() == 0


class SlimNextestArchiveTests(unittest.TestCase):
    def test_should_drop_member_filters_only_build_out_compile_artifacts(self) -> None:
        dropped = (
            "target/debug/build/libsqlite3-sys-abc/out/libsqlite3.a",
            "target/debug/build/libsqlite3-sys-abc/out/sqlite3.o",
            "target/debug/build/libsqlite3-sys-abc/out/flag_check.c",
            "target/debug/build/libsqlite3-sys-abc/out/flag_check",
            "target/debug/build/libsqlite3-sys-abc/out/bindgen.rs",
            "target/debug/build/ring-123/out/foo.h",
            "target/debug/build/ring-123/out/subdir/bar.d",
        )
        kept = (
            "target/debug/deps/steve_hub-1234",
            "target/debug/steve-hub",
            "target/nextest/binaries-metadata.json",
            "target/nextest/cargo-metadata.json",
            "target/nextest/libdirs/host/libstd.dylib",
            "target/debug/build/foo-123/out/libnative.so",
            "target/debug/build/foo-123/out/libnative.so.1",
            "target/debug/build/foo-123/out/libnative.dylib",
            "target/debug/build/foo-123/out/runtime-data.json",
            "target/debug/deps/something.a",  # outside build/*/out
        )
        for p in dropped:
            with self.subTest(drop=p):
                self.assertTrue(slim.should_drop_member(p))
        for p in kept:
            with self.subTest(keep=p):
                self.assertFalse(slim.should_drop_member(p))

    def test_repack_filters_static_files_compresses_long_distance_and_extracts_cleanly(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            archive = root / "rust-test-archive.tar.zst"
            # Two large near-identical binaries > 8 MiB apart to exercise long-distance matching.
            shared_body = (b"STEVE_SHARED_CODE_BLOCK_0123456789ABCDEF" * 6000)
            make_tar_zst(
                archive,
                [
                    ("target/nextest/binaries-metadata.json", b'{"rust-binaries":{}}', 0o644),
                    ("target/nextest/cargo-metadata.json", b'{"packages":[]}', 0o644),
                    ("target/debug/deps/test_a-111", b"A" * 64 + shared_body, 0o755),
                    ("target/debug/deps/test_b-222", b"B" * 64 + shared_body, 0o755),
                    ("target/debug/build/libsqlite3-sys-999/out/libsqlite3.a", b"\x00" * 50_000, 0o644),
                    ("target/debug/build/libsqlite3-sys-999/out/sqlite3.o", b"\x01" * 40_000, 0o644),
                    ("target/debug/build/libsqlite3-sys-999/out/bindgen.rs", b"pub fn x() {}", 0o644),
                    ("target/debug/build/libsqlite3-sys-999/out/flag_check", b"bin", 0o755),
                    ("target/debug/build/libsqlite3-sys-999/out/libkeep.so", b"SO_OK", 0o755),
                    ("target/nextest/libdirs/host/libstd.link", "libstd-real.so", 0o777),
                ],
            )
            buf = io.StringIO()
            metrics = slim.repack_archive(archive, zstd_level=3, window_log=27, out=buf)
            self.assertEqual(metrics.dropped_entries, 4)
            self.assertGreaterEqual(metrics.dropped_uncompressed_bytes, 90_000)
            self.assertEqual(metrics.kept_entries, 6)
            self.assertGreater(metrics.output_bytes, 0)
            self.assertIn("nextest-archive repack:", buf.getvalue())

            dest = root / "extracted"
            ex_buf = io.StringIO()
            ex = slim.extract_archive(archive, dest_dir=dest, window_log=27, remove_archive=True, out=ex_buf)
            self.assertTrue(ex.removed_archive)
            self.assertFalse(archive.exists())
            self.assertIn("nextest-archive extract:", ex_buf.getvalue())

            # Kept files + modes + symlinks preserved; dropped files absent.
            bin_a = dest / "target/debug/deps/test_a-111"
            self.assertEqual(bin_a.read_bytes(), b"A" * 64 + shared_body)
            self.assertTrue(os.access(bin_a, os.X_OK))
            self.assertEqual((dest / "target/debug/build/libsqlite3-sys-999/out/libkeep.so").read_bytes(), b"SO_OK")
            self.assertEqual(os.readlink(dest / "target/nextest/libdirs/host/libstd.link"), "libstd-real.so")
            self.assertFalse((dest / "target/debug/build/libsqlite3-sys-999/out/libsqlite3.a").exists())
            self.assertFalse((dest / "target/debug/build/libsqlite3-sys-999/out/sqlite3.o").exists())
            self.assertFalse((dest / "target/debug/build/libsqlite3-sys-999/out/bindgen.rs").exists())
            self.assertFalse((dest / "target/debug/build/libsqlite3-sys-999/out/flag_check").exists())

    def test_repack_rejects_path_traversal_and_corrupt_archive_without_clobbering(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            evil = root / "evil.tar.zst"
            make_tar_zst(evil, [("../escape.txt", b"nope", 0o644)])
            with self.assertRaises(slim.ArchiveError) as ctx:
                slim.repack_archive(evil, out=io.StringIO())
            self.assertEqual(ctx.exception.kind, slim.ArchiveErrorKind.INVALID_PATH)

            corrupt = root / "corrupt.tar.zst"
            corrupt.write_bytes(b"not a valid zstd stream at all")
            with self.assertRaises(slim.ArchiveError) as ctx2:
                slim.repack_archive(corrupt, out=io.StringIO())
            self.assertEqual(ctx2.exception.kind, slim.ArchiveErrorKind.CORRUPT_ARCHIVE)
            self.assertTrue(corrupt.exists())

            with self.assertRaises(slim.ArchiveError) as ctx3:
                slim.extract_archive(corrupt, dest_dir=root / "out", remove_archive=True, out=io.StringIO())
            self.assertEqual(ctx3.exception.kind, slim.ArchiveErrorKind.CORRUPT_ARCHIVE)
            self.assertTrue(corrupt.exists(), "failed extract must not delete archive")


if __name__ == "__main__":
    unittest.main()
