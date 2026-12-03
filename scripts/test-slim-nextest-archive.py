#!/usr/bin/env python3
"""Unit tests for `scripts/slim-nextest-archive.py`."""
from __future__ import annotations

import errno
import importlib.util
import io
import os
from pathlib import Path
import shutil
import signal
import subprocess
import sys
import tarfile
import tempfile
import unittest
from unittest import mock

SCRIPT = Path(__file__).with_name("slim-nextest-archive.py")
spec = importlib.util.spec_from_file_location("slim_nextest_archive", SCRIPT)
assert spec is not None and spec.loader is not None
slim = importlib.util.module_from_spec(spec)
sys.modules[spec.name] = slim
spec.loader.exec_module(slim)


def compress_raw_tar(dest: Path, raw_tar: bytes) -> None:
    """Compress raw tar bytes into a `.tar.zst` archive with zstd."""
    enc = subprocess.Popen(
        ["zstd", "-q", "-1", "-o", str(dest)],
        stdin=subprocess.PIPE,
        stderr=subprocess.PIPE,
    )
    assert enc.stdin is not None
    enc.stdin.write(raw_tar)
    enc.stdin.close()
    if enc.stderr is not None:
        enc.stderr.read()
        enc.stderr.close()
    assert enc.wait() == 0


def make_gnu_sparse_tar_entry(name: str, logical_size: int, chunks: list[tuple[int, bytes]], mode: int = 0o755) -> bytes:
    """Build a valid old-GNU sparse tar entry (`type=b'S'`) matching Linux `cargo nextest archive`."""
    payload = b"".join(data for _, data in chunks)
    ti = tarfile.TarInfo(name=name)
    ti.type = tarfile.GNUTYPE_SPARSE
    ti.mode = mode
    ti.size = len(payload)
    buf = bytearray(ti.tobuf(tarfile.GNU_FORMAT))
    assert len(buf) == 512
    pos = 386
    for off, data in chunks[:4]:
        buf[pos : pos + 12] = tarfile.itn(off, 12, tarfile.GNU_FORMAT)
        buf[pos + 12 : pos + 24] = tarfile.itn(len(data), 12, tarfile.GNU_FORMAT)
        pos += 24
    extra_blocks = bytearray()
    rem = chunks[4:]
    buf[482] = 1 if rem else 0
    buf[483:495] = tarfile.itn(logical_size, 12, tarfile.GNU_FORMAT)
    buf[148:156] = b"        "
    chksum = sum(buf)
    buf[148:156] = f"{chksum:06o}\x00 ".encode("ascii")
    while rem:
        batch, rem = rem[:21], rem[21:]
        eb = bytearray(512)
        epos = 0
        for off, data in batch:
            eb[epos : epos + 12] = tarfile.itn(off, 12, tarfile.GNU_FORMAT)
            eb[epos + 12 : epos + 24] = tarfile.itn(len(data), 12, tarfile.GNU_FORMAT)
            epos += 24
        eb[504] = 1 if rem else 0
        extra_blocks += eb
    pad = (-len(payload)) % 512
    return bytes(buf) + bytes(extra_blocks) + payload + (b"\x00" * pad)


def make_pax_sparse_10_tar_entry(
    name: str, logical_size: int, chunks: list[tuple[int, bytes]], mode: int = 0o755
) -> bytes:
    """Build a GNU PAX 1.0 sparse tar entry (`GNU.sparse.major=1`, `minor=0`)."""
    map_lines = [f"{len(chunks)}\n".encode("ascii")]
    for off, data in chunks:
        map_lines.append(f"{off}\n{len(data)}\n".encode("ascii"))
    map_raw = b"".join(map_lines)
    map_block = map_raw + (b"\x00" * ((-len(map_raw)) % 512))
    payload = map_block + b"".join(data for _, data in chunks)
    # GNU tar writes a short ustar placeholder name (<100 chars, no PAX `path` header) alongside `GNU.sparse.name`.
    ti = tarfile.TarInfo(name="GNUSparseFile.0/sparse_member")
    ti.type = tarfile.REGTYPE
    ti.mode = mode
    ti.size = len(payload)
    ti.pax_headers = {
        "GNU.sparse.major": "1",
        "GNU.sparse.minor": "0",
        "GNU.sparse.name": name,
        "GNU.sparse.realsize": str(logical_size),
    }
    buf = ti.tobuf(tarfile.PAX_FORMAT)
    pad = (-len(payload)) % 512
    return buf + payload + (b"\x00" * pad)


def make_regular_tar_entry(name: str, data: bytes, mode: int = 0o644) -> bytes:
    ti = tarfile.TarInfo(name=name)
    ti.type = tarfile.REGTYPE
    ti.mode = mode
    ti.size = len(data)
    buf = ti.tobuf(tarfile.PAX_FORMAT)
    pad = (-len(data)) % 512
    return buf + data + (b"\x00" * pad)


def expand_sparse_chunks(logical_size: int, chunks: list[tuple[int, bytes]]) -> bytes:
    out = bytearray(logical_size)
    for off, data in chunks:
        out[off : off + len(data)] = data
    return bytes(out)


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

    def test_repack_normalizes_gnu_and_pax_sparse_binaries_losslessly(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            archive = root / "sparse-linux.tar.zst"

            bin1_chunks = [(0, b"\x7fELF" + b"A" * 4092), (8192, b"B" * 3000)]
            bin1_size = 16384
            # >4 sparse extents exercises GNU extended sparse header blocks (`isextended=1`).
            bin2_chunks = [
                (0, b"\x7fELF" + b"1" * 1020),
                (4096, b"2" * 1024),
                (12288, b"3" * 512),
                (20480, b"4" * 777),
                (32768, b"5" * 1500),
            ]
            bin2_size = 40960
            # Long path (>100 chars) + PAX 1.0 sparse exercises PAX header regeneration without stale keys.
            long_name = "target/debug/deps/" + ("very_long_integration_test_binary_name_" * 3) + "deadbeef"
            pax_chunks = [(4096, b"\x7fELF" + b"P" * 2044), (16384, b"Q" * 1024)]
            pax_size = 24576
            meta_bytes = b'{"rust-binaries":{"steve_acp":{}}}'

            raw_tar = (
                make_gnu_sparse_tar_entry("target/debug/deps/steve_acp-a371812d0646626c", bin1_size, bin1_chunks)
                + make_gnu_sparse_tar_entry("target/debug/deps/workflow_step-11223344", bin2_size, bin2_chunks)
                + make_pax_sparse_10_tar_entry(long_name, pax_size, pax_chunks)
                + make_regular_tar_entry("target/debug/build/sqlite-1/out/libsqlite3.a", b"\x00" * 8192, 0o644)
                + make_regular_tar_entry("target/nextest/binaries-metadata.json", meta_bytes, 0o644)
                + make_regular_tar_entry("target/debug/deps/empty.d", b"", 0o644)
                + (b"\x00" * 1024)
            )
            compress_raw_tar(archive, raw_tar)

            repack_buf = io.StringIO()
            metrics = slim.repack_archive(archive, zstd_level=3, window_log=27, out=repack_buf)
            self.assertEqual(metrics.normalized_sparse_entries, 3)
            self.assertEqual(metrics.dropped_entries, 1)
            self.assertEqual(metrics.kept_entries, 5)
            self.assertEqual(metrics.kept_uncompressed_bytes, bin1_size + bin2_size + pax_size + len(meta_bytes))
            self.assertIn("sparse_normalized=3", repack_buf.getvalue())

            # Inspect repacked tar stream directly: every entry must be REGTYPE with no sparse headers.
            dec = subprocess.Popen(
                ["zstd", "-dq", "--long=27", "--stdout", str(archive)],
                stdout=subprocess.PIPE,
                stderr=subprocess.PIPE,
            )
            assert dec.stdout is not None
            seen_headers: dict[str, tuple[bytes, int, bool, dict[str, str]]] = {}
            with tarfile.open(fileobj=dec.stdout, mode="r|") as reader:
                for member in reader:
                    seen_headers[member.name] = (member.type, member.size, member.issparse(), dict(member.pax_headers))
                    src_f = reader.extractfile(member)
                    if src_f is not None:
                        src_f.read()
            while dec.stdout.read(65536):
                pass
            dec.stdout.close()
            if dec.stderr is not None:
                dec.stderr.read()
                dec.stderr.close()
            self.assertEqual(dec.wait(), 0)

            for expected_name, expected_size in (
                ("target/debug/deps/steve_acp-a371812d0646626c", bin1_size),
                ("target/debug/deps/workflow_step-11223344", bin2_size),
                (long_name, pax_size),
            ):
                mtype, msize, is_sparse, pax_h = seen_headers[expected_name]
                self.assertEqual(mtype, tarfile.REGTYPE, expected_name)
                self.assertEqual(msize, expected_size, expected_name)
                self.assertFalse(is_sparse, expected_name)
                self.assertFalse(any(k.startswith("GNU.sparse.") for k in pax_h), pax_h)

            # Re-packing an already-repacked archive must succeed cleanly (no SIGPIPE on padding).
            metrics2 = slim.repack_archive(archive, zstd_level=3, window_log=27, out=io.StringIO())
            self.assertEqual(metrics2.normalized_sparse_entries, 0)
            self.assertEqual(metrics2.kept_entries, 5)

            # Extract and verify exact byte-for-byte contents and executable permissions.
            dest = root / "hub-rs"
            ex_buf = io.StringIO()
            ex = slim.extract_archive(archive, dest_dir=dest, window_log=27, remove_archive=True, out=ex_buf)
            self.assertEqual(ex.extracted_files, 5)
            self.assertEqual(ex.extracted_bytes, bin1_size + bin2_size + pax_size + len(meta_bytes))
            self.assertIn("files=5", ex_buf.getvalue())

            for rel_path, expected_payload in (
                ("target/debug/deps/steve_acp-a371812d0646626c", expand_sparse_chunks(bin1_size, bin1_chunks)),
                ("target/debug/deps/workflow_step-11223344", expand_sparse_chunks(bin2_size, bin2_chunks)),
                (long_name, expand_sparse_chunks(pax_size, pax_chunks)),
            ):
                extracted = dest / rel_path
                self.assertEqual(extracted.read_bytes(), expected_payload, rel_path)
                self.assertTrue(os.access(extracted, os.X_OK), rel_path)
            self.assertEqual((dest / "target/nextest/binaries-metadata.json").read_bytes(), meta_bytes)
            self.assertEqual((dest / "target/debug/deps/empty.d").read_bytes(), b"")

    def test_rejects_corrupt_zero_byte_sparse_and_executable_binaries(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)

            # Broken `type=b'S'` with origsize=0 (exact failure mode when GNUTYPE_SPARSE is forwarded un-normalized).
            broken_sparse = root / "broken-sparse.tar.zst"
            raw_broken = make_gnu_sparse_tar_entry("target/debug/deps/broken-123", 0, []) + (b"\x00" * 1024)
            compress_raw_tar(broken_sparse, raw_broken)

            with self.assertRaises(slim.ArchiveError) as ctx1:
                slim.repack_archive(broken_sparse, zstd_level=3, window_log=27, out=io.StringIO())
            self.assertEqual(ctx1.exception.kind, slim.ArchiveErrorKind.CORRUPT_ARCHIVE)

            with self.assertRaises(slim.ArchiveError) as ctx2:
                slim.extract_archive(broken_sparse, dest_dir=root / "out1", window_log=27, out=io.StringIO())
            self.assertEqual(ctx2.exception.kind, slim.ArchiveErrorKind.CORRUPT_ARCHIVE)

            # 0-byte executable under `target/debug/deps/` must fail closed instead of silently listing 0 tests.
            zero_bin = root / "zero-bin.tar.zst"
            make_tar_zst(zero_bin, [("target/debug/deps/empty_exec-999", b"", 0o755)])

            with self.assertRaises(slim.ArchiveError) as ctx3:
                slim.repack_archive(zero_bin, zstd_level=3, window_log=27, out=io.StringIO())
            self.assertEqual(ctx3.exception.kind, slim.ArchiveErrorKind.CORRUPT_ARCHIVE)

            with self.assertRaises(slim.ArchiveError) as ctx4:
                slim.extract_archive(zero_bin, dest_dir=root / "out2", window_log=27, out=io.StringIO())
            self.assertEqual(ctx4.exception.kind, slim.ArchiveErrorKind.CORRUPT_ARCHIVE)

    def test_repack_reports_compressor_failure_mid_stream_over_decompressor_sigpipe(self) -> None:
        real_zstd = shutil.which("zstd")
        self.assertIsNotNone(real_zstd, "zstd must be installed to run this test")
        assert real_zstd is not None

        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            archive = root / "big.tar.zst"
            # Multi-MiB distinct payload so `zstd -dq` is actively blocked writing to the pipe
            # when the compressor aborts mid-stream, triggering a real OS SIGPIPE (rc=-13).
            chunk_a = bytes(range(256)) * (4 * 1024)  # 1 MiB
            make_tar_zst(
                archive,
                [
                    ("target/debug/deps/bin_a-111", chunk_a * 4, 0o755),
                    ("target/debug/deps/bin_b-222", chunk_a * 4, 0o755),
                    ("target/debug/deps/bin_c-333", chunk_a * 4, 0o755),
                ],
            )
            original_bytes = archive.read_bytes()

            fake_zstd = root / "fake-zstd.py"
            fake_zstd.write_text(
                f"#!{sys.executable}\n"
                "import os, signal, sys\n"
                f"REAL_ZSTD = {real_zstd!r}\n"
                "if any(a == '-d' or (a.startswith('-') and not a.startswith('--') and 'd' in a) for a in sys.argv[1:]):\n"
                "    if hasattr(signal, 'SIGPIPE'):\n"
                "        signal.signal(signal.SIGPIPE, signal.SIG_DFL)\n"
                "    os.execv(REAL_ZSTD, [REAL_ZSTD, *sys.argv[1:]])\n"
                "# Compressor mode: consume a small prefix, then abort mid-stream like ENOSPC.\n"
                "sys.stdin.buffer.read(131072)\n"
                "sys.stderr.write('zstd: error 70 : Write error : No space left on device\\n')\n"
                "sys.stderr.flush()\n"
                "raise SystemExit(70)\n",
                encoding="utf-8",
            )
            fake_zstd.chmod(0o755)

            with mock.patch.object(slim, "_require_tool", return_value=str(fake_zstd)):
                with self.assertRaises(slim.ArchiveError) as ctx:
                    slim.repack_archive(archive, zstd_level=3, window_log=27, out=io.StringIO())

            self.assertEqual(ctx.exception.kind, slim.ArchiveErrorKind.PROCESS_FAILED)
            msg = str(ctx.exception)
            self.assertTrue(
                msg.startswith("zstd compress failed (rc=70): zstd: error 70 : Write error : No space left on device"),
                msg,
            )
            self.assertIn("tar_error=", msg)
            self.assertIn("BrokenPipeError", msg)
            sigpipe = getattr(signal, "SIGPIPE", None)
            if sigpipe is not None:
                self.assertIn(f"zstd decompress rc={-sigpipe} (SIGPIPE after consumer failed)", msg)
            self.assertIn("last_member=", msg)
            self.assertIn("free_disk=", msg)
            # Original archive must remain intact and no temp file left behind.
            self.assertEqual(archive.read_bytes(), original_bytes)
            self.assertEqual(list(root.glob("*.repack.*.tmp")), [])

    def test_repack_reports_tar_error_over_decompressor_sigpipe(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            archive = root / "bad-tar-midstream.tar.zst"
            # Invalid tar header at offset 0 followed by several MiB of valid zstd payload so
            # `tarfile` raises ReadError immediately while `zstd -dq` is still streaming and hits
            # real OS SIGPIPE when `finally` closes `dec.stdout`.
            raw_tar = (b"X" * 512) + (bytes(range(256)) * (16 * 1024))
            compress_raw_tar(archive, raw_tar)

            with self.assertRaises(slim.ArchiveError) as ctx:
                slim.repack_archive(archive, zstd_level=3, window_log=27, out=io.StringIO())

            self.assertEqual(ctx.exception.kind, slim.ArchiveErrorKind.CORRUPT_ARCHIVE)
            msg = str(ctx.exception)
            self.assertTrue(msg.startswith("tar stream failed: ReadError:"), msg)
            self.assertIn("zstd compress rc=0", msg)
            sigpipe = getattr(signal, "SIGPIPE", None)
            if sigpipe is not None:
                self.assertIn(f"zstd decompress rc={-sigpipe} (SIGPIPE after consumer failed)", msg)

    def test_extract_reports_consumer_oserror_over_decompressor_sigpipe(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            archive = root / "extract-enospc.tar.zst"
            chunk = bytes(range(256)) * (4 * 1024)  # 1 MiB
            make_tar_zst(
                archive,
                [
                    ("target/debug/deps/first-111", chunk * 2, 0o755),
                    ("target/debug/deps/second-222", chunk * 4, 0o755),
                    ("target/debug/deps/third-333", chunk * 4, 0o755),
                ],
            )
            dest = root / "hub-rs"
            real_open = Path.open

            def fail_on_second(path_self: Path, *args: object, **kwargs: object) -> object:
                if path_self.name == "second-222":
                    raise OSError(errno.ENOSPC, "No space left on device")
                return real_open(path_self, *args, **kwargs)  # type: ignore[arg-type]

            with mock.patch.object(Path, "open", fail_on_second):
                with self.assertRaises(slim.ArchiveError) as ctx:
                    slim.extract_archive(archive, dest_dir=dest, window_log=27, remove_archive=True, out=io.StringIO())

            self.assertEqual(ctx.exception.kind, slim.ArchiveErrorKind.PROCESS_FAILED)
            msg = str(ctx.exception)
            self.assertTrue(msg.startswith("tar extract failed: OSError:"), msg)
            self.assertIn("No space left on device", msg)
            sigpipe = getattr(signal, "SIGPIPE", None)
            if sigpipe is not None:
                self.assertIn(f"zstd decompress rc={-sigpipe} (SIGPIPE after consumer failed)", msg)
            self.assertIn("last_member='target/debug/deps/second-222'", msg)
            self.assertTrue(archive.exists(), "failed extract must not remove archive")

    def test_resolve_repack_and_extract_error_causal_matrix(self) -> None:
        sigpipe_rc = -getattr(signal, "SIGPIPE", 13)

        self.assertIsNone(
            slim._resolve_repack_error(tar_error=None, enc_rc=0, enc_err="", dec_rc=0, dec_err="")
        )
        self.assertIsNone(
            slim._resolve_extract_error(tar_error=None, dec_rc=0, dec_err="")
        )

        # Compressor fails on flush after tar finished cleanly (`tar_error=None, dec_rc=0`).
        err_flush = slim._resolve_repack_error(
            tar_error=None,
            enc_rc=70,
            enc_err="Write error : No space left on device",
            dec_rc=0,
            dec_err="",
            free_disk="0.0 MiB",
        )
        assert err_flush is not None
        self.assertEqual(err_flush.kind, slim.ArchiveErrorKind.PROCESS_FAILED)
        self.assertIn("zstd compress failed (rc=70): Write error : No space left on device", str(err_flush))
        self.assertIn("tar_error=none", str(err_flush))
        self.assertIn("zstd decompress rc=0", str(err_flush))
        self.assertIn("free_disk=0.0 MiB", str(err_flush))

        # Genuine non-SIGPIPE decompressor failure causes downstream tar ReadError.
        err_dec = slim._resolve_repack_error(
            tar_error=tarfile.ReadError("empty file"),
            enc_rc=0,
            enc_err="",
            dec_rc=39,
            dec_err="Unknown frame descriptor",
        )
        assert err_dec is not None
        self.assertEqual(err_dec.kind, slim.ArchiveErrorKind.CORRUPT_ARCHIVE)
        self.assertTrue(str(err_dec).startswith("zstd decompress failed (rc=39): Unknown frame descriptor"))
        self.assertIn("tar_error=ReadError: empty file", str(err_dec))
        self.assertIn("zstd compress rc=0", str(err_dec))

        # Consumer OSError while compressor exited 0 and decompressor died of SIGPIPE.
        err_os = slim._resolve_repack_error(
            tar_error=OSError("disk I/O error"),
            enc_rc=0,
            enc_err="",
            dec_rc=sigpipe_rc,
            dec_err="",
            last_member="target/debug/deps/hub-1",
        )
        assert err_os is not None
        self.assertEqual(err_os.kind, slim.ArchiveErrorKind.PROCESS_FAILED)
        self.assertTrue(str(err_os).startswith("tar stream failed: OSError: disk I/O error"))
        self.assertIn("SIGPIPE after consumer failed", str(err_os))

        # Decompressor fails at frame checksum after tar completed cleanly.
        err_eof = slim._resolve_repack_error(
            tar_error=None,
            enc_rc=0,
            enc_err="",
            dec_rc=39,
            dec_err="Data corruption detected",
        )
        assert err_eof is not None
        self.assertEqual(err_eof.kind, slim.ArchiveErrorKind.CORRUPT_ARCHIVE)
        self.assertTrue(str(err_eof).startswith("zstd decompress failed (rc=39): Data corruption detected"))


if __name__ == "__main__":
    unittest.main()
