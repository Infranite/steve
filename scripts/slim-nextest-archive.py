#!/usr/bin/env python3
"""Slim and extract cargo-nextest `.tar.zst` archives with long-distance zstd compression.

Why this exists:
`cargo nextest archive` writes single-threaded zstd with an 8 MiB sliding window (or 128 MiB
with `--zstd-long`) and archives build-script `out/` directories wholesale when a crate emits
`cargo:rustc-link-search=native=...` (packing already-linked static `.a`/`.o` archives).
Workspace integration test binaries (especially `steve-hub`) can exceed 128 MiB each, so a
512 MiB sliding window (`--long=29`) with multi-threaded zstd (`-T0 -6`) plus filtering out
compile/link-only files under `target/<profile>/build/*/out/` substantially shrinks transfer
size without touching any test binary, metadata JSON, or runtime shared library.

Usage:
    python3 scripts/slim-nextest-archive.py repack rust-test-archive.tar.zst
    python3 scripts/slim-nextest-archive.py extract rust-test-archive.tar.zst --to hub-rs --remove-archive
"""
from __future__ import annotations

import argparse
from dataclasses import dataclass
from enum import Enum
import os
from pathlib import Path, PurePosixPath
import shutil
import subprocess
import sys
import tarfile
import time
from typing import Sequence, TextIO

# 2^29 bytes = 512 MiB sliding window: spans multiple consecutive `steve-hub` binaries (~150-350 MiB
# each) for cross-binary deduplication while staying well within 14-16 GiB CI runner RAM.
DEFAULT_ZSTD_WINDOW_LOG = 29
# Compression level 6 balances ratio (~25-55% smaller than nextest default) against fast wall-clock
# time across all runner CPU cores (`-T0`).
DEFAULT_ZSTD_LEVEL = 6
STREAM_COPY_CHUNK_BYTES = 1024 * 1024

# Compile/link-only files inside `target/<profile>/build/<crate>/out/` that cargo-nextest archives
# because of `cargo:rustc-link-search=native=...` even though they are already statically linked.
EXCLUDED_BUILD_OUT_SUFFIXES: tuple[str, ...] = (
    ".a",
    ".rlib",
    ".lib",
    ".o",
    ".obj",
    ".c",
    ".cc",
    ".cpp",
    ".h",
    ".hpp",
    ".rs",
    ".d",
    ".log",
    ".pdb",
)
EXCLUDED_BUILD_OUT_NAMES: frozenset[str] = frozenset({
    "flag_check",
    "flag_check.exe",
})


class ArchiveErrorKind(str, Enum):
    MISSING_TOOL = "missing_tool"
    INVALID_PATH = "invalid_path"
    CORRUPT_ARCHIVE = "corrupt_archive"
    PROCESS_FAILED = "process_failed"


class ArchiveError(RuntimeError):
    def __init__(self, kind: ArchiveErrorKind, message: str) -> None:
        super().__init__(message)
        self.kind = kind


@dataclass(frozen=True)
class RepackMetrics:
    input_bytes: int
    output_bytes: int
    kept_entries: int
    kept_uncompressed_bytes: int
    dropped_entries: int
    dropped_uncompressed_bytes: int
    elapsed_seconds: float
    window_log: int
    zstd_level: int


@dataclass(frozen=True)
class ExtractMetrics:
    archive_bytes: int
    elapsed_seconds: float
    window_log: int
    removed_archive: bool


def _require_tool(name: str) -> str:
    resolved = shutil.which(name)
    if not resolved:
        raise ArchiveError(ArchiveErrorKind.MISSING_TOOL, f"required tool {name!r} not found on PATH")
    return resolved


def normalize_tar_member_name(name: str) -> PurePosixPath:
    """Validate a tar member path is strictly relative without `..` traversal."""
    cleaned = name
    while cleaned.startswith("./"):
        cleaned = cleaned[2:]
    if not cleaned:
        return PurePosixPath(".")
    if cleaned.startswith("/") or "\\" in cleaned:
        raise ArchiveError(ArchiveErrorKind.INVALID_PATH, f"unsafe archive member path: {name!r}")
    path = PurePosixPath(cleaned)
    if any(part == ".." for part in path.parts):
        raise ArchiveError(ArchiveErrorKind.INVALID_PATH, f"path traversal in archive member: {name!r}")
    return path


def should_drop_member(name: str) -> bool:
    """Return True only for compile/link-only files under `target/<profile>/build/<pkg>/out/`."""
    path = normalize_tar_member_name(name)
    parts = path.parts
    # Expected layout: target / <profile> / build / <pkg-hash> / out / <file...>
    if len(parts) < 6 or parts[0] != "target" or parts[2] != "build" or parts[4] != "out":
        return False
    leaf = parts[-1]
    if leaf in EXCLUDED_BUILD_OUT_NAMES:
        return True
    lower = leaf.lower()
    return any(lower.endswith(suffix) for suffix in EXCLUDED_BUILD_OUT_SUFFIXES)


def _format_mib(num_bytes: int) -> str:
    return f"{num_bytes / (1024 * 1024):.1f} MiB"


def _append_step_summary(line: str) -> None:
    summary_path = os.environ.get("GITHUB_STEP_SUMMARY")
    if not summary_path:
        return
    try:
        with open(summary_path, "a", encoding="utf-8") as f:
            f.write(line + "\n")
    except OSError:
        pass


def repack_archive(
    archive_path: Path,
    *,
    output_path: Path | None = None,
    zstd_level: int = DEFAULT_ZSTD_LEVEL,
    window_log: int = DEFAULT_ZSTD_WINDOW_LOG,
    threads: int = 0,
    out: TextIO = sys.stdout,
) -> RepackMetrics:
    """Stream-repack a `.tar.zst` archive, filtering build-only files and applying long-distance zstd."""
    zstd = _require_tool("zstd")
    src = archive_path.resolve()
    if not src.is_file():
        raise ArchiveError(ArchiveErrorKind.INVALID_PATH, f"archive not found: {src}")
    dst = output_path.resolve() if output_path is not None else src
    tmp_dst = dst.with_name(f".{dst.name}.repack.{os.getpid()}.tmp")
    input_bytes = src.stat().st_size
    started = time.monotonic()

    kept_entries = 0
    kept_bytes = 0
    dropped_entries = 0
    dropped_bytes = 0

    dec: subprocess.Popen[bytes] | None = None
    enc: subprocess.Popen[bytes] | None = None
    tar_error: Exception | None = None
    try:
        dec = subprocess.Popen(
            [zstd, "-dq", f"--long={max(window_log, 27)}", "--stdout", str(src)],
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
        )
        enc = subprocess.Popen(
            [zstd, "-q", f"-{zstd_level}", f"--long={window_log}", f"-T{threads}", "-o", str(tmp_dst)],
            stdin=subprocess.PIPE,
            stderr=subprocess.PIPE,
        )
        assert dec.stdout is not None and enc.stdin is not None
        try:
            with (
                tarfile.open(fileobj=dec.stdout, mode="r|") as reader,
                tarfile.open(fileobj=enc.stdin, mode="w|", format=tarfile.PAX_FORMAT) as writer,
            ):
                for member in reader:
                    normalize_tar_member_name(member.name)
                    if member.isfile() and should_drop_member(member.name):
                        dropped_entries += 1
                        dropped_bytes += member.size
                        # Drain payload so streaming tar reader advances cleanly.
                        src_stream = reader.extractfile(member)
                        if src_stream is not None:
                            while src_stream.read(STREAM_COPY_CHUNK_BYTES):
                                pass
                        continue
                    kept_entries += 1
                    if member.isfile():
                        kept_bytes += member.size
                        src_stream = reader.extractfile(member)
                        writer.addfile(member, src_stream)
                    else:
                        writer.addfile(member)
        except (tarfile.TarError, EOFError, OSError) as err:
            tar_error = err
        finally:
            try:
                enc.stdin.close()
            except OSError:
                pass
            try:
                dec.stdout.close()
            except OSError:
                pass

        dec_err = dec.stderr.read().decode("utf-8", errors="replace").strip() if dec.stderr else ""
        enc_err = enc.stderr.read().decode("utf-8", errors="replace").strip() if enc.stderr else ""
        if dec.stderr:
            dec.stderr.close()
        if enc.stderr:
            enc.stderr.close()
        dec_rc = dec.wait()
        enc_rc = enc.wait()
        if dec_rc != 0:
            raise ArchiveError(ArchiveErrorKind.CORRUPT_ARCHIVE, f"zstd decompress failed (rc={dec_rc}): {dec_err}")
        if tar_error is not None:
            raise ArchiveError(ArchiveErrorKind.CORRUPT_ARCHIVE, f"tar stream failed: {tar_error}") from None
        if enc_rc != 0:
            raise ArchiveError(ArchiveErrorKind.PROCESS_FAILED, f"zstd compress failed (rc={enc_rc}): {enc_err}")
        if kept_entries == 0:
            raise ArchiveError(ArchiveErrorKind.CORRUPT_ARCHIVE, "repacked archive contains zero entries")

        os.replace(tmp_dst, dst)
    except BaseException:
        for proc in (dec, enc):
            if proc is not None:
                if proc.poll() is None:
                    proc.kill()
                    proc.wait()
                for stream in (proc.stdin, proc.stdout, proc.stderr):
                    if stream is not None and not stream.closed:
                        try:
                            stream.close()
                        except OSError:
                            pass
        tmp_dst.unlink(missing_ok=True)
        raise

    elapsed = max(0.001, time.monotonic() - started)
    output_bytes = dst.stat().st_size
    metrics = RepackMetrics(
        input_bytes=input_bytes,
        output_bytes=output_bytes,
        kept_entries=kept_entries,
        kept_uncompressed_bytes=kept_bytes,
        dropped_entries=dropped_entries,
        dropped_uncompressed_bytes=dropped_bytes,
        elapsed_seconds=elapsed,
        window_log=window_log,
        zstd_level=zstd_level,
    )
    ratio = (kept_bytes / output_bytes) if output_bytes else 0.0
    summary = (
        f"nextest-archive repack: raw={_format_mib(kept_bytes)} "
        f"dropped={dropped_entries} files ({_format_mib(dropped_bytes)}) "
        f"input={_format_mib(input_bytes)} -> output={_format_mib(output_bytes)} "
        f"(ratio={ratio:.2f}x, zstd=-{zstd_level} --long={window_log}, {elapsed:.1f}s)"
    )
    print(summary, file=out, flush=True)
    _append_step_summary(f"- {summary}")
    return metrics


def extract_archive(
    archive_path: Path,
    *,
    dest_dir: Path,
    window_log: int = DEFAULT_ZSTD_WINDOW_LOG,
    remove_archive: bool = False,
    out: TextIO = sys.stdout,
) -> ExtractMetrics:
    """Decompress and extract a long-distance `.tar.zst` archive safely into `dest_dir`.

    Streams `zstd -d` through Python's `tarfile` and drains trailing tar zero-padding to EOF so
    `zstd` never hits SIGPIPE and always completes full frame-checksum verification (`rc == 0`).
    """
    zstd = _require_tool("zstd")
    src = archive_path.resolve()
    if not src.is_file():
        raise ArchiveError(ArchiveErrorKind.INVALID_PATH, f"archive not found: {src}")
    dest = dest_dir.resolve()
    dest.mkdir(parents=True, exist_ok=True)
    archive_bytes = src.stat().st_size
    started = time.monotonic()

    dec: subprocess.Popen[bytes] | None = None
    tar_error: Exception | None = None
    extracted_entries = 0
    try:
        dec = subprocess.Popen(
            [zstd, "-dq", f"--long={max(window_log, 27)}", "--stdout", str(src)],
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
        )
        assert dec.stdout is not None
        try:
            with tarfile.open(fileobj=dec.stdout, mode="r|") as reader:
                for member in reader:
                    rel = normalize_tar_member_name(member.name)
                    if str(rel) == ".":
                        continue
                    target = dest.joinpath(*rel.parts)
                    target.parent.mkdir(parents=True, exist_ok=True)
                    resolved_parent = target.parent.resolve()
                    if resolved_parent != dest and dest not in resolved_parent.parents:
                        raise ArchiveError(
                            ArchiveErrorKind.INVALID_PATH,
                            f"archive member escapes destination via symlink parent: {member.name!r}",
                        )
                    if member.isdir():
                        target.mkdir(parents=True, exist_ok=True)
                    elif member.issym():
                        if target.exists() or target.is_symlink():
                            target.unlink()
                        os.symlink(member.linkname, target)
                    elif member.islnk():
                        link_rel = normalize_tar_member_name(member.linkname)
                        link_src = dest.joinpath(*link_rel.parts)
                        if target.exists() or target.is_symlink():
                            target.unlink()
                        os.link(link_src, target)
                    elif member.isfile():
                        if target.exists() or target.is_symlink():
                            target.unlink()
                        src_stream = reader.extractfile(member)
                        assert src_stream is not None
                        with target.open("wb") as dst_f:
                            shutil.copyfileobj(src_stream, dst_f, length=STREAM_COPY_CHUNK_BYTES)
                        os.chmod(target, member.mode & 0o7777)
                    extracted_entries += 1
            # Drain trailing tar EOF padding so zstd finishes cleanly and verifies its frame checksum.
            while dec.stdout.read(STREAM_COPY_CHUNK_BYTES):
                pass
        except (tarfile.TarError, EOFError, OSError) as err:
            tar_error = err
        finally:
            try:
                dec.stdout.close()
            except OSError:
                pass

        dec_err = dec.stderr.read().decode("utf-8", errors="replace").strip() if dec.stderr else ""
        if dec.stderr:
            dec.stderr.close()
        dec_rc = dec.wait()
        if dec_rc != 0:
            raise ArchiveError(ArchiveErrorKind.CORRUPT_ARCHIVE, f"zstd decompress failed (rc={dec_rc}): {dec_err}")
        if tar_error is not None:
            raise ArchiveError(ArchiveErrorKind.CORRUPT_ARCHIVE, f"tar extract failed: {tar_error}") from None
        if extracted_entries == 0:
            raise ArchiveError(ArchiveErrorKind.CORRUPT_ARCHIVE, "extracted archive contained zero entries")
    except BaseException:
        if dec is not None:
            if dec.poll() is None:
                dec.kill()
                dec.wait()
            for stream in (dec.stdin, dec.stdout, dec.stderr):
                if stream is not None and not stream.closed:
                    try:
                        stream.close()
                    except OSError:
                        pass
        raise

    removed = False
    if remove_archive:
        src.unlink()
        removed = True

    elapsed = max(0.001, time.monotonic() - started)
    mib_s = (archive_bytes / (1024 * 1024)) / elapsed
    metrics = ExtractMetrics(
        archive_bytes=archive_bytes,
        elapsed_seconds=elapsed,
        window_log=window_log,
        removed_archive=removed,
    )
    summary = (
        f"nextest-archive extract: archive={_format_mib(archive_bytes)} "
        f"elapsed={elapsed:.1f}s ({mib_s:.1f} MiB/s, --long={window_log}, removed={removed})"
    )
    print(summary, file=out, flush=True)
    _append_step_summary(f"- {summary}")
    return metrics


def build_parser() -> argparse.ArgumentParser:
    parser = argparse.ArgumentParser(description=__doc__)
    sub = parser.add_subparsers(dest="command", required=True)

    rp = sub.add_parser("repack", help="filter compile-only build outputs and recompress with long-distance zstd")
    rp.add_argument("archive", type=Path, help="path to `.tar.zst` produced by `cargo nextest archive`")
    rp.add_argument("--output", type=Path, help="optional output path (defaults to replacing input atomically)")
    rp.add_argument("--zstd-level", type=int, default=DEFAULT_ZSTD_LEVEL)
    rp.add_argument("--window-log", type=int, default=DEFAULT_ZSTD_WINDOW_LOG)
    rp.add_argument("--threads", type=int, default=0)

    ex = sub.add_parser("extract", help="decompress and extract a long-distance `.tar.zst` archive")
    ex.add_argument("archive", type=Path, help="path to `.tar.zst` archive")
    ex.add_argument("--to", dest="dest_dir", type=Path, required=True, help="destination directory (e.g. hub-rs)")
    ex.add_argument("--window-log", type=int, default=DEFAULT_ZSTD_WINDOW_LOG)
    ex.add_argument("--remove-archive", action="store_true", help="delete archive immediately after successful extract")
    return parser


def main(argv: Sequence[str] | None = None) -> int:
    args = build_parser().parse_args(argv)
    try:
        if args.command == "repack":
            repack_archive(
                args.archive,
                output_path=args.output,
                zstd_level=args.zstd_level,
                window_log=args.window_log,
                threads=args.threads,
            )
        elif args.command == "extract":
            extract_archive(
                args.archive,
                dest_dir=args.dest_dir,
                window_log=args.window_log,
                remove_archive=args.remove_archive,
            )
        else:
            raise AssertionError(f"unexpected command {args.command!r}")
    except ArchiveError as err:
        print(f"✗ [{err.kind.value}] {err}", file=sys.stderr, flush=True)
        return 1
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
