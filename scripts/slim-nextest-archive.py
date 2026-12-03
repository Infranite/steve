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
import signal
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
    normalized_sparse_entries: int
    elapsed_seconds: float
    window_log: int
    zstd_level: int


@dataclass(frozen=True)
class ExtractMetrics:
    archive_bytes: int
    extracted_files: int
    extracted_bytes: int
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


def _is_target_binary_path(rel: PurePosixPath) -> bool:
    """Return True for compiled executable paths under `target/<profile>/` or `target/<profile>/deps/`."""
    parts = rel.parts
    if len(parts) < 3 or parts[0] != "target" or parts[1] == "nextest":
        return False
    return len(parts) == 3 or (len(parts) == 4 and parts[2] == "deps")


def _validate_tar_member(rel: PurePosixPath, member: tarfile.TarInfo) -> None:
    """Fail loudly on corrupt sparse headers or 0-byte compiled test executables."""
    if member.type == tarfile.GNUTYPE_SPARSE and member.size == 0:
        raise ArchiveError(
            ArchiveErrorKind.CORRUPT_ARCHIVE,
            f"corrupt 0-byte GNU sparse tar entry: {member.name!r}",
        )
    if member.isfile() and member.size == 0 and (member.mode & 0o111) != 0 and _is_target_binary_path(rel):
        raise ArchiveError(
            ArchiveErrorKind.CORRUPT_ARCHIVE,
            f"0-byte executable binary in archive: {member.name!r}",
        )


def _normalize_tarinfo(member: tarfile.TarInfo) -> tarfile.TarInfo:
    """Build a fresh PAX-compatible TarInfo with sparse regular files normalized to REGTYPE.

    `cargo nextest archive` on Linux encodes sparse ELF binaries as `GNUTYPE_SPARSE` (`b'S'`)
    entries. Python's `tarfile.TarFile.addfile()` does not serialize GNU sparse extent tables,
    so forwarding a `GNUTYPE_SPARSE` `TarInfo` writes a `type=b'S'` header with `origsize=0`
    while still streaming the full de-sparsified payload; readers then skip that payload and
    extract a 0-byte executable. Emitting a clean `REGTYPE` (`b'0'`) `TarInfo` with empty
    `pax_headers` preserves every logical byte and lets long-distance zstd compress zero runs.
    """
    out_info = tarfile.TarInfo(name=member.name)
    out_info.type = tarfile.REGTYPE if member.isfile() else member.type
    out_info.size = member.size if member.isfile() else 0
    out_info.mode = member.mode
    out_info.mtime = member.mtime
    out_info.uid = member.uid
    out_info.gid = member.gid
    out_info.uname = member.uname
    out_info.gname = member.gname
    out_info.linkname = member.linkname
    out_info.devmajor = member.devmajor
    out_info.devminor = member.devminor
    out_info.pax_headers = {}
    out_info.sparse = None
    return out_info


def _format_mib(num_bytes: int) -> str:
    return f"{num_bytes / (1024 * 1024):.1f} MiB"


def _is_sigpipe_returncode(rc: int) -> bool:
    """Return True when a child process terminated with SIGPIPE because its reader closed the pipe."""
    sigpipe = getattr(signal, "SIGPIPE", None)
    return sigpipe is not None and rc == -sigpipe


def _is_decompressor_pipe_consequence(rc: int, stderr: str) -> bool:
    """Return True when the decompressor died only because the consumer closed its stdout pipe."""
    return _is_sigpipe_returncode(rc) or (rc != 0 and "broken pipe" in stderr.lower())


def _format_exception(err: BaseException | None) -> str:
    if err is None:
        return "none"
    return f"{type(err).__name__}: {err}"


def _format_proc_status(
    label: str,
    rc: int,
    stderr: str,
    *,
    sigpipe_consequence: bool = False,
) -> str:
    if _is_sigpipe_returncode(rc):
        note = "SIGPIPE after consumer failed" if sigpipe_consequence else "SIGPIPE"
        suffix = f": {stderr}" if stderr else ""
        return f"{label} rc={rc} ({note}){suffix}"
    if sigpipe_consequence and rc != 0 and "broken pipe" in stderr.lower():
        return f"{label} rc={rc} (pipe closed after consumer failed): {stderr}"
    if stderr:
        return f"{label} rc={rc}: {stderr}"
    return f"{label} rc={rc}"


def _format_free_disk(directory: Path) -> str | None:
    try:
        free_bytes = shutil.disk_usage(directory).free
    except OSError:
        return None
    return _format_mib(free_bytes)


def _format_context(last_member: str | None, free_disk: str | None) -> str:
    parts: list[str] = []
    if last_member is not None:
        parts.append(f"last_member={last_member!r}")
    if free_disk is not None:
        parts.append(f"free_disk={free_disk}")
    return f"; {', '.join(parts)}" if parts else ""


def _resolve_repack_error(
    *,
    tar_error: Exception | None,
    enc_rc: int,
    enc_err: str,
    dec_rc: int,
    dec_err: str,
    last_member: str | None = None,
    free_disk: str | None = None,
) -> ArchiveError | None:
    """Resolve repack pipeline failures in causal order without masking root causes behind SIGPIPE."""
    if enc_rc == 0 and tar_error is None and dec_rc == 0:
        return None

    dec_pipe_closed = _is_decompressor_pipe_consequence(dec_rc, dec_err)
    consumer_failed = tar_error is not None or enc_rc != 0
    ctx_suffix = _format_context(last_member, free_disk)
    tar_summary = f"tar_error={_format_exception(tar_error)}"
    enc_summary = _format_proc_status("zstd compress", enc_rc, enc_err)
    dec_summary = _format_proc_status(
        "zstd decompress",
        dec_rc,
        dec_err,
        sigpipe_consequence=consumer_failed and dec_pipe_closed,
    )

    # 1. Compressor failure (`enc_rc != 0`) is always a downstream process failure (e.g. disk full,
    #    OOM/signal kill, invalid options). It causes `BrokenPipeError` in the tar writer and, once
    #    `finally` closes `dec.stdout`, SIGPIPE in the decompressor; report the compressor first.
    if enc_rc != 0:
        return ArchiveError(
            ArchiveErrorKind.PROCESS_FAILED,
            f"zstd compress failed (rc={enc_rc}): {enc_err or '<no stderr>'}; "
            f"{tar_summary}; {dec_summary}{ctx_suffix}",
        )

    # 2. Genuine non-SIGPIPE decompressor failure (corrupt or truncated zstd input) precedes any
    #    downstream `tarfile` read/EOF error it caused.
    if dec_rc != 0 and not dec_pipe_closed:
        return ArchiveError(
            ArchiveErrorKind.CORRUPT_ARCHIVE,
            f"zstd decompress failed (rc={dec_rc}): {dec_err or '<no stderr>'}; "
            f"{tar_summary}; {enc_summary}{ctx_suffix}",
        )

    # 3. Tar loop failure while compressor exited 0 and decompressor either succeeded or only hit
    #    SIGPIPE after the consumer closed `dec.stdout`.
    if tar_error is not None:
        kind = (
            ArchiveErrorKind.CORRUPT_ARCHIVE
            if isinstance(tar_error, (tarfile.TarError, EOFError))
            else ArchiveErrorKind.PROCESS_FAILED
        )
        return ArchiveError(
            kind,
            f"tar stream failed: {_format_exception(tar_error)}; "
            f"{enc_summary}; {dec_summary}{ctx_suffix}",
        )

    # 4. Decompressor failed after the tar stream finished cleanly (e.g. frame checksum mismatch).
    return ArchiveError(
        ArchiveErrorKind.CORRUPT_ARCHIVE,
        f"zstd decompress failed (rc={dec_rc}): {dec_err or '<no stderr>'}; "
        f"{tar_summary}; {enc_summary}{ctx_suffix}",
    )


def _resolve_extract_error(
    *,
    tar_error: Exception | None,
    dec_rc: int,
    dec_err: str,
    last_member: str | None = None,
    free_disk: str | None = None,
) -> ArchiveError | None:
    """Resolve extract pipeline failures in causal order without masking consumer errors behind SIGPIPE."""
    if tar_error is None and dec_rc == 0:
        return None

    dec_pipe_closed = _is_decompressor_pipe_consequence(dec_rc, dec_err)
    ctx_suffix = _format_context(last_member, free_disk)
    tar_summary = f"tar_error={_format_exception(tar_error)}"
    dec_summary = _format_proc_status(
        "zstd decompress",
        dec_rc,
        dec_err,
        sigpipe_consequence=tar_error is not None and dec_pipe_closed,
    )

    if dec_rc != 0 and not dec_pipe_closed:
        return ArchiveError(
            ArchiveErrorKind.CORRUPT_ARCHIVE,
            f"zstd decompress failed (rc={dec_rc}): {dec_err or '<no stderr>'}; "
            f"{tar_summary}{ctx_suffix}",
        )
    if tar_error is not None:
        kind = (
            ArchiveErrorKind.CORRUPT_ARCHIVE
            if isinstance(tar_error, (tarfile.TarError, EOFError))
            else ArchiveErrorKind.PROCESS_FAILED
        )
        return ArchiveError(
            kind,
            f"tar extract failed: {_format_exception(tar_error)}; {dec_summary}{ctx_suffix}",
        )
    return ArchiveError(
        ArchiveErrorKind.CORRUPT_ARCHIVE,
        f"zstd decompress failed (rc={dec_rc}): {dec_err or '<no stderr>'}; "
        f"{tar_summary}{ctx_suffix}",
    )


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
    normalized_sparse_entries = 0

    dec: subprocess.Popen[bytes] | None = None
    enc: subprocess.Popen[bytes] | None = None
    tar_error: Exception | None = None
    last_member: str | None = None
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
                tarfile.open(
                    fileobj=enc.stdin,
                    mode="w|",
                    format=tarfile.PAX_FORMAT,
                    copybufsize=STREAM_COPY_CHUNK_BYTES,
                ) as writer,
            ):
                for member in reader:
                    last_member = member.name
                    rel = normalize_tar_member_name(member.name)
                    _validate_tar_member(rel, member)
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
                    out_info = _normalize_tarinfo(member)
                    if member.isfile():
                        if member.issparse() or member.type == tarfile.GNUTYPE_SPARSE:
                            normalized_sparse_entries += 1
                        kept_bytes += out_info.size
                        src_stream = reader.extractfile(member)
                        assert src_stream is not None
                        writer.addfile(out_info, src_stream)
                    else:
                        writer.addfile(out_info)
            # Drain trailing tar EOF padding so zstd finishes cleanly and verifies its frame checksum.
            while dec.stdout.read(STREAM_COPY_CHUNK_BYTES):
                pass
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
        repack_err = _resolve_repack_error(
            tar_error=tar_error,
            enc_rc=enc_rc,
            enc_err=enc_err,
            dec_rc=dec_rc,
            dec_err=dec_err,
            last_member=last_member,
            free_disk=_format_free_disk(dst.parent) if (enc_rc != 0 or tar_error is not None) else None,
        )
        if repack_err is not None:
            raise repack_err from None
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
        normalized_sparse_entries=normalized_sparse_entries,
        elapsed_seconds=elapsed,
        window_log=window_log,
        zstd_level=zstd_level,
    )
    ratio = (kept_bytes / output_bytes) if output_bytes else 0.0
    summary = (
        f"nextest-archive repack: raw={_format_mib(kept_bytes)} "
        f"dropped={dropped_entries} files ({_format_mib(dropped_bytes)}) "
        f"sparse_normalized={normalized_sparse_entries} "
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
    last_member: str | None = None
    extracted_entries = 0
    extracted_files = 0
    extracted_bytes = 0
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
                    last_member = member.name
                    rel = normalize_tar_member_name(member.name)
                    _validate_tar_member(rel, member)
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
                        written = 0
                        with target.open("wb") as dst_f:
                            while True:
                                chunk = src_stream.read(STREAM_COPY_CHUNK_BYTES)
                                if not chunk:
                                    break
                                dst_f.write(chunk)
                                written += len(chunk)
                        if written != member.size:
                            raise ArchiveError(
                                ArchiveErrorKind.CORRUPT_ARCHIVE,
                                f"truncated extraction for {member.name!r}: expected {member.size} bytes, got {written}",
                            )
                        os.chmod(target, member.mode & 0o7777)
                        extracted_files += 1
                        extracted_bytes += written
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
        extract_err = _resolve_extract_error(
            tar_error=tar_error,
            dec_rc=dec_rc,
            dec_err=dec_err,
            last_member=last_member,
            free_disk=_format_free_disk(dest) if tar_error is not None else None,
        )
        if extract_err is not None:
            raise extract_err from None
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
        extracted_files=extracted_files,
        extracted_bytes=extracted_bytes,
        elapsed_seconds=elapsed,
        window_log=window_log,
        removed_archive=removed,
    )
    summary = (
        f"nextest-archive extract: archive={_format_mib(archive_bytes)} "
        f"files={extracted_files} raw={_format_mib(extracted_bytes)} "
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
