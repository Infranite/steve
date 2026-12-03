#!/usr/bin/env python3
"""Clean ephemeral per-run files and enforce a disk cap on a self-hosted runner workspace.

Runs as a post-step (`if: always()`) on self-hosted macOS CI and Release jobs:
1. Deletes per-run ephemeral artifacts inside the checkout (`GITHUB_WORKSPACE`),
   such as `rust-test-archive.tar.zst`, `release-restic`, `release-assets`,
   `web/dist`, and extracted `hub-rs/target` directories.
2. Removes explicitly completed (`--remove-local-archive`), expired (`> 2h`), and stale
   `.tmp.` local handoff archives inside `$RUNNER_WORKSPACE/rust-test-archives`.
3. Measures total disk usage under the runner workspace (`RUNNER_WORKSPACE`)
   without following symlinks.
4. If usage exceeds `SELF_HOSTED_WORKSPACE_MAX_GB` (150 GiB), first prunes rebuildable
   persistent `cargo-target-*` directories (oldest first) until usage is back under the cap;
   only if usage still remains over the cap after all persistent caches are removed, falls back
   to evicting surviving unkept local handoff archives (oldest first).
"""
from __future__ import annotations

import argparse
from dataclasses import dataclass
import os
from pathlib import Path
import shutil
import sys
import time
from typing import Mapping, Sequence

# Maximum allowed size of `RUNNER_WORKSPACE` (checkout + persistent Cargo target caches +
# staged local test archives) before caches are pruned. Leaves generous headroom for two
# Cargo target trees (~20-40 GiB combined) while preventing unbounded disk growth.
SELF_HOSTED_WORKSPACE_MAX_GB = 150
BYTES_PER_GIB = 1024 ** 3

DEFAULT_EPHEMERAL_PATHS: tuple[str, ...] = (
    "rust-test-archive.tar.zst",
    "hub-rs/target",
    "release-restic",
    "release-assets",
    "web/dist",
    "ci-build-artifacts",
    "ci-artifacts",
)
PERSISTENT_TARGET_PREFIX = "cargo-target-"
LOCAL_ARCHIVES_DIR = "rust-test-archives"
# 2 hours spans the 60m build + 45m test timeout ceilings so concurrent Release runs never
# delete an active CI local handoff archive, while stale archives still expire deterministically.
LOCAL_ARCHIVE_MAX_AGE_SECONDS = 2 * 60 * 60
LOCAL_ARCHIVE_TMP_MARKER = ".tmp."
# 30 minutes exceeds any cross-filesystem `.tmp.` copy duration during `stage`, preventing a
# concurrent prune from deleting an in-flight staging file while still reaping abandoned temps.
LOCAL_ARCHIVE_TMP_MAX_AGE_SECONDS = 30 * 60


@dataclass(frozen=True)
class PruneReport:
    removed_ephemeral: tuple[str, ...]
    pruned_caches: tuple[str, ...]
    bytes_before_prune: int
    bytes_after_prune: int
    limit_bytes: int
    removed_local_archives: tuple[str, ...] = ()


def directory_size_bytes(root: Path) -> int:
    """Recursively sum file sizes under `root` without following symlinks."""
    if not root.exists() and not root.is_symlink():
        return 0
    if root.is_symlink():
        try:
            return root.lstat().st_size
        except OSError:
            return 0
    if root.is_file():
        try:
            return root.lstat().st_size
        except OSError:
            return 0

    total = 0
    stack: list[Path] = [root]
    while stack:
        current = stack.pop()
        try:
            with os.scandir(current) as entries:
                for entry in entries:
                    try:
                        if entry.is_symlink():
                            total += entry.stat(follow_symlinks=False).st_size
                        elif entry.is_dir(follow_symlinks=False):
                            stack.append(Path(entry.path))
                        else:
                            total += entry.stat(follow_symlinks=False).st_size
                    except OSError:
                        continue
        except OSError:
            continue
    return total


def _remove_path(path: Path) -> None:
    if path.is_symlink() or path.is_file():
        path.unlink(missing_ok=True)
    elif path.is_dir():
        shutil.rmtree(path, ignore_errors=False)


def _is_within(child: Path, root: Path) -> bool:
    try:
        child.relative_to(root)
        return True
    except ValueError:
        return False


def remove_ephemeral_paths(checkout: Path, rel_paths: Sequence[str] = DEFAULT_EPHEMERAL_PATHS) -> list[str]:
    """Delete ephemeral artifacts inside `checkout`, refusing any path escaping `checkout`."""
    removed: list[str] = []
    if not checkout.is_dir():
        return removed
    root_resolved = checkout.resolve()
    for rel in rel_paths:
        rel_path = Path(rel)
        if rel_path.is_absolute() or ".." in rel_path.parts:
            continue
        candidate = checkout / rel_path
        if not candidate.exists() and not candidate.is_symlink():
            continue
        # Refuse removing through symlinked parent directories outside the checkout root.
        parent_resolved = candidate.parent.resolve()
        if not _is_within(parent_resolved, root_resolved):
            continue
        if not candidate.is_symlink():
            cand_resolved = candidate.resolve()
            if not _is_within(cand_resolved, root_resolved) or cand_resolved == root_resolved:
                continue
        _remove_path(candidate)
        removed.append(rel)
    return removed


def _valid_archive_filename(name: str, flag: str) -> str:
    if not name or name in (".", "..") or "/" in name or "\\" in name or ".." in name or Path(name).name != name:
        raise ValueError(f"{flag} must be a plain filename, got {name!r}")
    return name


def _iter_local_archive_files(workspace_resolved: Path) -> tuple[Path, list[tuple[float, Path]]]:
    archives_dir = workspace_resolved / LOCAL_ARCHIVES_DIR
    if not archives_dir.exists() or archives_dir.is_symlink() or not archives_dir.is_dir():
        return archives_dir, []
    archives_resolved = archives_dir.resolve()
    if not _is_within(archives_resolved, workspace_resolved) or archives_resolved == workspace_resolved:
        return archives_resolved, []
    files: list[tuple[float, Path]] = []
    with os.scandir(archives_resolved) as entries:
        for entry in entries:
            if entry.is_symlink() or not entry.is_file(follow_symlinks=False):
                continue
            cand = Path(entry.path)
            cand_resolved = cand.resolve()
            if not _is_within(cand_resolved, archives_resolved) or cand_resolved == archives_resolved:
                continue
            try:
                mtime = entry.stat(follow_symlinks=False).st_mtime
            except OSError:
                mtime = 0.0
            files.append((mtime, cand))
    files.sort(key=lambda item: (item[0], item[1].name))
    return archives_resolved, files


def prune_workspace(
    *,
    checkout: Path | None,
    workspace: Path | None,
    limit_bytes: int = SELF_HOSTED_WORKSPACE_MAX_GB * BYTES_PER_GIB,
    ephemeral_paths: Sequence[str] = DEFAULT_EPHEMERAL_PATHS,
    persistent_prefix: str = PERSISTENT_TARGET_PREFIX,
    keep_local_archive: str | None = None,
    remove_local_archive: str | None = None,
    local_archive_max_age_seconds: float = LOCAL_ARCHIVE_MAX_AGE_SECONDS,
    local_archive_tmp_max_age_seconds: float = LOCAL_ARCHIVE_TMP_MAX_AGE_SECONDS,
    now: float | None = None,
) -> PruneReport:
    if keep_local_archive is not None:
        keep_local_archive = _valid_archive_filename(keep_local_archive, "--keep-local-archive")
    if remove_local_archive is not None:
        remove_local_archive = _valid_archive_filename(remove_local_archive, "--remove-local-archive")

    removed_ephemeral = remove_ephemeral_paths(checkout, ephemeral_paths) if checkout is not None else []

    if workspace is None or not workspace.is_dir():
        return PruneReport(
            removed_ephemeral=tuple(removed_ephemeral),
            pruned_caches=(),
            bytes_before_prune=0,
            bytes_after_prune=0,
            limit_bytes=limit_bytes,
        )

    workspace_resolved = workspace.resolve()
    effective_now = time.time() if now is None else now
    removed_local_archives: list[str] = []

    # 1. Remove explicitly finished, expired, and stale leftover `.tmp.` local handoff files.
    _, local_files = _iter_local_archive_files(workspace_resolved)
    surviving_local_files: list[tuple[float, Path]] = []
    for mtime, cand in local_files:
        is_kept = keep_local_archive is not None and cand.name == keep_local_archive
        age = effective_now - mtime
        if LOCAL_ARCHIVE_TMP_MARKER in cand.name:
            if not is_kept and age >= local_archive_tmp_max_age_seconds:
                cand.unlink(missing_ok=True)
                removed_local_archives.append(cand.name)
            continue
        expired = not is_kept and age >= local_archive_max_age_seconds
        explicit_rm = remove_local_archive is not None and cand.name == remove_local_archive and not is_kept
        if explicit_rm or expired:
            cand.unlink(missing_ok=True)
            removed_local_archives.append(cand.name)
        else:
            surviving_local_files.append((mtime, cand))

    before_bytes = directory_size_bytes(workspace_resolved)
    current_bytes = before_bytes
    pruned: list[str] = []

    if current_bytes > limit_bytes:
        # 2a. Prune rebuildable persistent target caches first (oldest first) so active sibling
        # runs' <2h handoff archives are preserved whenever disk cap can be met from caches.
        candidates: list[tuple[float, Path]] = []
        with os.scandir(workspace_resolved) as entries:
            for entry in entries:
                if not entry.name.startswith(persistent_prefix):
                    continue
                if entry.is_symlink() or not entry.is_dir(follow_symlinks=False):
                    continue
                cand = Path(entry.path)
                cand_resolved = cand.resolve()
                if not _is_within(cand_resolved, workspace_resolved) or cand_resolved == workspace_resolved:
                    continue
                try:
                    mtime = entry.stat(follow_symlinks=False).st_mtime
                except OSError:
                    mtime = 0.0
                candidates.append((mtime, cand))

        candidates.sort(key=lambda item: (item[0], item[1].name))
        for _, cand in candidates:
            if current_bytes <= limit_bytes:
                break
            cand_size = directory_size_bytes(cand)
            shutil.rmtree(cand)
            pruned.append(cand.name)
            current_bytes = max(0, current_bytes - cand_size)

        # 2b. Only if still above the cap after emptying persistent caches, evict surviving
        # non-kept local handoff archives (oldest first) as a last resort.
        if current_bytes > limit_bytes:
            for _, cand in surviving_local_files:
                if current_bytes <= limit_bytes:
                    break
                if keep_local_archive is not None and cand.name == keep_local_archive:
                    continue
                cand_size = directory_size_bytes(cand)
                cand.unlink(missing_ok=True)
                removed_local_archives.append(cand.name)
                current_bytes = max(0, current_bytes - cand_size)

        current_bytes = directory_size_bytes(workspace_resolved)

    return PruneReport(
        removed_ephemeral=tuple(removed_ephemeral),
        pruned_caches=tuple(pruned),
        bytes_before_prune=before_bytes,
        bytes_after_prune=current_bytes,
        limit_bytes=limit_bytes,
        removed_local_archives=tuple(removed_local_archives),
    )


def format_gib(num_bytes: int) -> str:
    return f"{num_bytes / BYTES_PER_GIB:.2f} GiB"


def build_parser() -> argparse.ArgumentParser:
    parser = argparse.ArgumentParser(description="Clean ephemeral artifacts and enforce self-hosted disk cap.")
    parser.add_argument("--checkout", type=Path, default=None, help="checkout directory (default: GITHUB_WORKSPACE)")
    parser.add_argument("--workspace", type=Path, default=None, help="runner workspace root (default: RUNNER_WORKSPACE)")
    parser.add_argument("--max-gb", type=float, default=SELF_HOSTED_WORKSPACE_MAX_GB, help="disk cap in GiB")
    parser.add_argument("--keep-local-archive", default=None, help="local handoff archive filename to protect from pruning")
    parser.add_argument("--remove-local-archive", default=None, help="local handoff archive filename to remove immediately")
    parser.add_argument(
        "--local-archive-max-age-seconds",
        type=float,
        default=LOCAL_ARCHIVE_MAX_AGE_SECONDS,
        help="delete unkept local handoff archives older than this age in seconds",
    )
    parser.add_argument(
        "--local-archive-tmp-max-age-seconds",
        type=float,
        default=LOCAL_ARCHIVE_TMP_MAX_AGE_SECONDS,
        help="delete unkept `.tmp.` staging leftovers older than this age in seconds",
    )
    return parser


def main(argv: Sequence[str] | None = None, env: Mapping[str, str] = os.environ) -> int:
    args = build_parser().parse_args(argv)
    if args.max_gb <= 0:
        print("error: --max-gb must be positive", file=sys.stderr)
        return 2
    if args.local_archive_max_age_seconds < 0:
        print("error: --local-archive-max-age-seconds must be non-negative", file=sys.stderr)
        return 2
    if args.local_archive_tmp_max_age_seconds < 0:
        print("error: --local-archive-tmp-max-age-seconds must be non-negative", file=sys.stderr)
        return 2
    try:
        keep_name = (
            _valid_archive_filename(args.keep_local_archive, "--keep-local-archive")
            if args.keep_local_archive is not None
            else None
        )
        remove_name = (
            _valid_archive_filename(args.remove_local_archive, "--remove-local-archive")
            if args.remove_local_archive is not None
            else None
        )
    except ValueError as err:
        print(f"error: {err}", file=sys.stderr)
        return 2

    checkout = args.checkout or (Path(env["GITHUB_WORKSPACE"]) if env.get("GITHUB_WORKSPACE") else None)
    workspace = args.workspace or (Path(env["RUNNER_WORKSPACE"]) if env.get("RUNNER_WORKSPACE") else None)
    limit_bytes = int(args.max_gb * BYTES_PER_GIB)

    report = prune_workspace(
        checkout=checkout,
        workspace=workspace,
        limit_bytes=limit_bytes,
        keep_local_archive=keep_name,
        remove_local_archive=remove_name,
        local_archive_max_age_seconds=args.local_archive_max_age_seconds,
        local_archive_tmp_max_age_seconds=args.local_archive_tmp_max_age_seconds,
    )
    print(
        "self-hosted cache prune: "
        f"ephemeral_removed={list(report.removed_ephemeral)} "
        f"local_archives_removed={list(report.removed_local_archives)} "
        f"caches_pruned={list(report.pruned_caches)} "
        f"before={format_gib(report.bytes_before_prune)} "
        f"after={format_gib(report.bytes_after_prune)} "
        f"limit={format_gib(report.limit_bytes)}"
    )
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
