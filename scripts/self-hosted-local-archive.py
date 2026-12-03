#!/usr/bin/env python3
"""Hand off compiled Rust test archives on local disk on self-hosted macOS runners.

Why this exists:
When both `rust-build-macos` and `rust-test-macos` execute on the same self-hosted macOS
machine, uploading a ~3 GiB archive to GitHub Artifacts and downloading it right back on the
same disk wastes minutes and fails over slow links. Instead, `rust-build-macos` stages the
archive under `$RUNNER_WORKSPACE/rust-test-archives/run-<run_id>-<run_attempt>.tar.zst`, and
`rust-test-macos` locates that exact file directly on disk.

When the archive is missing or empty, `locate` writes `status=missing` to `GITHUB_OUTPUT`
and exits `0` so the dedicated `Require self-hosted local Rust test archive` workflow gate
step fails structurally and `scripts/rerun-unacquired.py` falls back cleanly to GitHub-hosted
runners on the next attempt. Genuine configuration or security errors (invalid IDs, symlinks,
path escapes, non-file paths) exit non-zero directly in `locate` without setting `status=missing`
so they fail fast and are never masked by an automatic rerun.
"""
from __future__ import annotations

import argparse
from dataclasses import dataclass
import errno
import os
from pathlib import Path
import shutil
import sys
from typing import Mapping, Sequence

LOCAL_ARCHIVES_DIR = "rust-test-archives"
LOCAL_ARCHIVE_PREFIX = "run-"
LOCAL_ARCHIVE_SUFFIX = ".tar.zst"
FALLBACK_MISSING_REASONS = frozenset({"missing", "empty"})
COPY_CHUNK_BYTES = 1024 * 1024


class LocalArchiveError(RuntimeError):
    def __init__(self, reason: str, message: str) -> None:
        super().__init__(message)
        self.reason = reason


@dataclass(frozen=True)
class StageResult:
    dest: Path
    size_bytes: int


@dataclass(frozen=True)
class LocateResult:
    path: Path
    size_bytes: int


def _validate_positive_decimal(value: str, label: str) -> str:
    if not value or not value.isascii() or not value.isdigit() or int(value) <= 0:
        raise LocalArchiveError("invalid_id", f"{label} must be a positive integer, got {value!r}")
    return value


def archive_filename(run_id: str, run_attempt: str) -> str:
    rid = _validate_positive_decimal(run_id, "run_id")
    att = _validate_positive_decimal(run_attempt, "run_attempt")
    return f"{LOCAL_ARCHIVE_PREFIX}{rid}-{att}{LOCAL_ARCHIVE_SUFFIX}"


def _is_within(child: Path, root: Path) -> bool:
    try:
        child.relative_to(root)
        return True
    except ValueError:
        return False


def _validate_workspace_root(workspace: Path) -> Path:
    if workspace.is_symlink():
        raise LocalArchiveError("invalid_workspace", f"workspace must not be a symlink: {workspace}")
    if not workspace.is_dir():
        raise LocalArchiveError("missing_workspace", f"workspace directory does not exist: {workspace}")
    return workspace.resolve()


def _resolve_archives_dir(workspace_resolved: Path, *, create: bool) -> Path:
    archives_dir = workspace_resolved / LOCAL_ARCHIVES_DIR
    if archives_dir.is_symlink():
        raise LocalArchiveError("symlink", f"local archives directory must not be a symlink: {archives_dir}")
    if create:
        archives_dir.mkdir(parents=True, exist_ok=True)
    elif not archives_dir.exists():
        raise LocalArchiveError("missing", f"local archives directory does not exist: {archives_dir}")
    elif not archives_dir.is_dir():
        raise LocalArchiveError("not_dir", f"local archives path is not a directory: {archives_dir}")
    archives_resolved = archives_dir.resolve()
    if not _is_within(archives_resolved, workspace_resolved):
        raise LocalArchiveError("escape", f"local archives directory escapes workspace: {archives_dir}")
    return archives_resolved


def _copy_via_temp_and_replace(src: Path, dest: Path) -> None:
    tmp_dest = dest.with_name(f".{dest.name}.tmp.{os.getpid()}")
    try:
        with src.open("rb") as fsrc, tmp_dest.open("wb") as fdst:
            shutil.copyfileobj(fsrc, fdst, COPY_CHUNK_BYTES)
        os.replace(tmp_dest, dest)
        src.unlink()
    except BaseException:
        tmp_dest.unlink(missing_ok=True)
        raise


def stage_archive(
    *,
    src: Path,
    workspace: Path,
    run_id: str,
    run_attempt: str,
) -> StageResult:
    filename = archive_filename(run_id, run_attempt)
    if src.is_symlink():
        raise LocalArchiveError("symlink", f"source archive must not be a symlink: {src}")
    if not src.exists() or not src.is_file():
        raise LocalArchiveError("missing_source", f"source archive does not exist or is not a file: {src}")
    src_stat = src.stat(follow_symlinks=False)
    if src_stat.st_size <= 0:
        raise LocalArchiveError("empty_source", f"source archive is empty: {src}")

    workspace_resolved = _validate_workspace_root(workspace)
    archives_resolved = _resolve_archives_dir(workspace_resolved, create=True)
    dest = archives_resolved / filename
    if dest.is_symlink():
        raise LocalArchiveError("symlink", f"destination archive must not be a symlink: {dest}")

    try:
        os.replace(src, dest)
    except OSError as err:
        if err.errno != errno.EXDEV:
            raise
        _copy_via_temp_and_replace(src, dest)

    # Refresh mtime to staging completion so age-based pruning starts cleanly from handoff time.
    os.utime(dest, None)
    dest_stat = dest.stat(follow_symlinks=False)
    return StageResult(dest=dest.resolve(), size_bytes=dest_stat.st_size)


def locate_archive(
    *,
    workspace: Path,
    run_id: str,
    run_attempt: str,
) -> LocateResult:
    filename = archive_filename(run_id, run_attempt)
    workspace_resolved = _validate_workspace_root(workspace)
    archives_resolved = _resolve_archives_dir(workspace_resolved, create=False)
    candidate = archives_resolved / filename
    if candidate.is_symlink():
        raise LocalArchiveError("symlink", f"local test archive must not be a symlink: {candidate}")
    if not candidate.exists():
        raise LocalArchiveError("missing", f"local test archive not found at {candidate}")
    if not candidate.is_file():
        raise LocalArchiveError("not_file", f"local test archive path is not a regular file: {candidate}")
    resolved = candidate.resolve()
    if not _is_within(resolved, archives_resolved):
        raise LocalArchiveError("escape", f"local test archive escapes archives directory: {candidate}")
    st = resolved.stat(follow_symlinks=False)
    if st.st_size <= 0:
        raise LocalArchiveError("empty", f"local test archive is 0 bytes: {resolved}")
    return LocateResult(path=resolved, size_bytes=st.st_size)


def _format_mib(num_bytes: int) -> str:
    return f"{num_bytes / (1024 * 1024):.1f} MiB"


def _write_key_value(path: Path | None, key: str, value: str) -> None:
    if path is None:
        return
    with path.open("a", encoding="utf-8") as handle:
        handle.write(f"{key}={value}\n")


def _append_step_summary(line: str, env: Mapping[str, str]) -> None:
    summary_path = env.get("GITHUB_STEP_SUMMARY")
    if not summary_path:
        return
    try:
        with Path(summary_path).open("a", encoding="utf-8") as handle:
            handle.write(f"- {line}\n")
    except OSError:
        pass


def build_parser() -> argparse.ArgumentParser:
    parser = argparse.ArgumentParser(description=__doc__)
    sub = parser.add_subparsers(dest="command", required=True)

    st = sub.add_parser("stage", help="move compiled test archive to persistent self-hosted runner storage")
    st.add_argument("--src", type=Path, required=True, help="source `.tar.zst` archive path")
    st.add_argument("--workspace", type=Path, required=True, help="runner persistent workspace root")
    st.add_argument("--run-id", required=True, help="GitHub Actions run ID")
    st.add_argument("--run-attempt", required=True, help="GitHub Actions run attempt")

    loc = sub.add_parser("locate", help="verify and expose local test archive path for this run/attempt")
    loc.add_argument("--workspace", type=Path, required=True, help="runner persistent workspace root")
    loc.add_argument("--run-id", required=True, help="GitHub Actions run ID")
    loc.add_argument("--run-attempt", required=True, help="GitHub Actions run attempt")
    loc.add_argument("--github-env", type=Path, default=None, help="GITHUB_ENV file to write ARCHIVE_FILE to")
    loc.add_argument("--github-output", type=Path, default=None, help="GITHUB_OUTPUT file to write status=found|missing to")
    return parser


def main(argv: Sequence[str] | None = None, env: Mapping[str, str] = os.environ) -> int:
    args = build_parser().parse_args(argv)
    if args.command == "stage":
        try:
            res = stage_archive(
                src=args.src,
                workspace=args.workspace,
                run_id=args.run_id,
                run_attempt=args.run_attempt,
            )
        except LocalArchiveError as err:
            print(f"✗ self-hosted-local-archive stage failed ({err.reason}): {err}", file=sys.stderr, flush=True)
            return 1
        summary = (
            f"self-hosted-local-archive stage: path={res.dest} size={_format_mib(res.size_bytes)} "
            f"run_id={args.run_id} run_attempt={args.run_attempt}"
        )
        print(summary, flush=True)
        _append_step_summary(summary, env)
        return 0

    if args.command == "locate":
        gh_env_path = args.github_env or (Path(env["GITHUB_ENV"]) if env.get("GITHUB_ENV") else None)
        gh_output_path = args.github_output or (Path(env["GITHUB_OUTPUT"]) if env.get("GITHUB_OUTPUT") else None)
        try:
            res = locate_archive(
                workspace=args.workspace,
                run_id=args.run_id,
                run_attempt=args.run_attempt,
            )
        except LocalArchiveError as err:
            if err.reason in FALLBACK_MISSING_REASONS:
                _write_key_value(gh_output_path, "status", "missing")
                summary = (
                    f"self-hosted-local-archive locate: status=missing reason={err.reason} "
                    f"run_id={args.run_id} run_attempt={args.run_attempt}"
                )
                print(f"{summary} ({err})", file=sys.stderr, flush=True)
                _append_step_summary(summary, env)
                return 0
            print(f"✗ self-hosted-local-archive locate failed ({err.reason}): {err}", file=sys.stderr, flush=True)
            return 1

        _write_key_value(gh_env_path, "ARCHIVE_FILE", str(res.path))
        _write_key_value(gh_output_path, "status", "found")

        summary = (
            f"self-hosted-local-archive locate: path={res.path} size={_format_mib(res.size_bytes)} "
            f"run_id={args.run_id} run_attempt={args.run_attempt}"
        )
        print(summary, flush=True)
        _append_step_summary(summary, env)
        return 0

    raise AssertionError(f"unexpected command {args.command!r}")


if __name__ == "__main__":
    raise SystemExit(main())
