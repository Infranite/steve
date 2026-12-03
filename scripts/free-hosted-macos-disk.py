#!/usr/bin/env python3
"""Reclaim unused preinstalled disk space on GitHub-hosted macOS Rust CI runners.

GitHub-hosted `macos-15` ARM64 images ship with ~9 Xcode versions, 24+ Simulator runtimes,
Android SDK/NDKs, 12 .NET SDKs, 4 Java JDKs, and desktop browsers, leaving tight headroom for
building and archiving the full Rust workspace (`cargo nextest archive` + `slim-nextest-archive.py`).
The `rust-build-macos` and `rust-test-macos` jobs need only the active Xcode/Command Line Tools
linker/SDK, Rust, Python, Node, and standard UNIX tools.

Safety contract:
- Runs ONLY when `sys.platform == "darwin"` AND `RUNNER_ENVIRONMENT == "github-hosted"`.
  Self-hosted macOS runners (`RUNNER_ENVIRONMENT=self-hosted`) and developer machines (unset)
  exit 0 immediately without touching the filesystem.
- Protects the active Xcode bundle resolved from `xcode-select -p`, `/Applications/Xcode.app`
  (and its symlink target), and `/Library/Developer/CommandLineTools`. If `xcode-select -p`
  fails or times out, skips ALL Xcode bundle removal (fail-closed).
- Prints `df -h` before and after cleanup, records per-category reclaimed space and timings,
  and appends a one-line summary to `GITHUB_STEP_SUMMARY` when present.
"""
from __future__ import annotations

import argparse
from dataclasses import dataclass
from enum import Enum
import os
from pathlib import Path
import shutil
import subprocess
import sys
import time
from typing import Callable, Mapping, Sequence, TextIO

ALLOWED_PLATFORM = "darwin"
ALLOWED_RUNNER_ENVIRONMENT = "github-hosted"

BYTES_PER_GIB = 1024 ** 3
XCODE_SELECT_TIMEOUT_SECONDS = 30
SIMCTL_TIMEOUT_SECONDS = 120
REMOVE_TIMEOUT_SECONDS = 300
DF_TIMEOUT_SECONDS = 30

XCODE_BUNDLE_PREFIX = "Xcode_"
XCODE_BUNDLE_SUFFIX = ".app"
MIN_ANDROID_ENV_PATH_PARTS = 3


class CleanupStatus(str, Enum):
    REMOVED = "removed"
    SKIPPED = "skipped"
    DRY_RUN = "dry_run"
    FAILED = "failed"


@dataclass(frozen=True)
class CommandResult:
    returncode: int
    stdout: str
    stderr: str


@dataclass(frozen=True)
class DiskSnapshot:
    total_bytes: int
    used_bytes: int
    free_bytes: int


@dataclass(frozen=True)
class TargetOutcome:
    category: str
    target: str
    status: CleanupStatus
    detail: str = ""


@dataclass(frozen=True)
class CategoryMetrics:
    category: str
    removed_count: int
    failed_count: int
    reclaimed_bytes: int
    elapsed_seconds: float


@dataclass(frozen=True)
class CleanupReport:
    executed: bool
    skip_reason: str | None
    dry_run: bool
    before: DiskSnapshot | None
    after: DiskSnapshot | None
    categories: tuple[CategoryMetrics, ...]
    outcomes: tuple[TargetOutcome, ...]
    elapsed_seconds: float

    @property
    def reclaimed_bytes(self) -> int:
        if self.before is None or self.after is None:
            return 0
        return max(0, self.after.free_bytes - self.before.free_bytes)


CommandRunner = Callable[[Sequence[str], int], CommandResult]
DiskUsageFn = Callable[[Path], DiskSnapshot]
RemovePathFn = Callable[[Path, bool], tuple[bool, str]]


def default_run_command(cmd: Sequence[str], timeout_seconds: int) -> CommandResult:
    try:
        proc = subprocess.run(
            list(cmd),
            capture_output=True,
            text=True,
            timeout=timeout_seconds,
            check=False,
        )
        return CommandResult(returncode=proc.returncode, stdout=proc.stdout, stderr=proc.stderr)
    except FileNotFoundError as err:
        return CommandResult(returncode=127, stdout="", stderr=str(err))
    except subprocess.TimeoutExpired:
        return CommandResult(returncode=124, stdout="", stderr=f"command timed out after {timeout_seconds}s")
    except OSError as err:
        return CommandResult(returncode=1, stdout="", stderr=str(err))


def default_disk_usage(path: Path) -> DiskSnapshot:
    usage = shutil.disk_usage(path)
    return DiskSnapshot(total_bytes=usage.total, used_bytes=usage.used, free_bytes=usage.free)


def format_gib(num_bytes: int) -> str:
    return f"{num_bytes / BYTES_PER_GIB:.2f} GiB"


def _is_within(child: Path, parent: Path) -> bool:
    try:
        child.relative_to(parent)
        return True
    except ValueError:
        return False


def _enclosing_app_bundle(path: Path) -> Path | None:
    """Return the enclosing `*.app` bundle for a developer path like `.../Xcode_16.4.app/Contents/Developer`."""
    for candidate in (path, *path.parents):
        if candidate.name.endswith(XCODE_BUNDLE_SUFFIX):
            return candidate
    return None


def _resolve_safe(path: Path) -> Path:
    try:
        return path.resolve(strict=False)
    except OSError:
        return path


def _append_step_summary(line: str, env: Mapping[str, str]) -> None:
    summary_path = env.get("GITHUB_STEP_SUMMARY")
    if not summary_path:
        return
    try:
        with open(summary_path, "a", encoding="utf-8") as handle:
            handle.write(line + "\n")
    except OSError:
        pass


def _print_df(
    label: str,
    probe_paths: Sequence[Path],
    run_cmd: CommandRunner,
    out: TextIO,
) -> None:
    unique_paths: list[str] = []
    seen: set[str] = set()
    for p in probe_paths:
        if p.exists():
            text = str(p)
            if text not in seen:
                seen.add(text)
                unique_paths.append(text)
    cmd = ["df", "-h", *unique_paths] if unique_paths else ["df", "-h"]
    res = run_cmd(cmd, DF_TIMEOUT_SECONDS)
    print(f"=== df -h ({label}) ===", file=out, flush=True)
    if res.stdout.strip():
        print(res.stdout.rstrip(), file=out, flush=True)
    elif res.stderr.strip():
        print(f"warning: df -h failed (rc={res.returncode}): {res.stderr.strip()}", file=out, flush=True)


def _path_exists_or_symlink(path: Path) -> bool:
    return path.exists() or path.is_symlink()


def _make_default_remover(
    *,
    root: Path,
    home: Path,
    run_cmd: CommandRunner,
) -> RemovePathFn:
    root_resolved = _resolve_safe(root)
    home_resolved = _resolve_safe(home)
    is_real_root = root_resolved == Path("/")

    def remove_path(target: Path, use_sudo: bool) -> tuple[bool, str]:
        target_resolved = _resolve_safe(target) if not target.is_symlink() else _resolve_safe(target.parent) / target.name
        if target_resolved == root_resolved or target_resolved == home_resolved:
            return False, f"refusing to delete protected root/home path: {target}"
        if not _is_within(target_resolved, root_resolved):
            return False, f"refusing to delete path outside root {root_resolved}: {target}"

        if is_real_root:
            cmd = ["rm", "-rf", "--", str(target)]
            if use_sudo and os.geteuid() != 0:
                cmd = ["sudo", "-n", *cmd]
            res = run_cmd(cmd, REMOVE_TIMEOUT_SECONDS)
            if res.returncode == 0:
                return True, ""
            return False, res.stderr.strip() or f"rm exited with code {res.returncode}"

        try:
            if target.is_symlink() or target.is_file():
                target.unlink(missing_ok=True)
            elif target.is_dir():
                shutil.rmtree(target)
            return True, ""
        except OSError as err:
            return False, str(err)

    return remove_path


def _discover_unused_xcodes(
    *,
    root: Path,
    run_cmd: CommandRunner,
) -> tuple[list[Path], list[TargetOutcome]]:
    """Find non-active `/Applications/Xcode_*.app` bundles, failing closed if `xcode-select -p` fails."""
    outcomes: list[TargetOutcome] = []
    res = run_cmd(["xcode-select", "-p"], XCODE_SELECT_TIMEOUT_SECONDS)
    active_raw = res.stdout.strip()
    if res.returncode != 0 or not active_raw:
        detail = res.stderr.strip() or f"rc={res.returncode}"
        outcomes.append(
            TargetOutcome(
                category="xcode",
                target="xcode-select -p",
                status=CleanupStatus.SKIPPED,
                detail=f"skipping Xcode cleanup (fail-closed): {detail}",
            )
        )
        return [], outcomes

    protected: set[Path] = set()
    active_path = Path(active_raw)
    # When testing against a synthetic root, map absolute `/Applications/...` under `root`.
    root_resolved = _resolve_safe(root)
    if root_resolved != Path("/") and active_path.is_absolute() and not _is_within(active_path, root_resolved):
        active_path = root / active_path.relative_to("/")

    active_app = _enclosing_app_bundle(active_path)
    if active_app is not None:
        protected.add(active_app)
        protected.add(_resolve_safe(active_app))

    default_link = root / "Applications" / "Xcode.app"
    if _path_exists_or_symlink(default_link):
        protected.add(default_link)
        protected.add(_resolve_safe(default_link))

    clt_dir = root / "Library" / "Developer" / "CommandLineTools"
    protected.add(clt_dir)
    protected.add(_resolve_safe(clt_dir))

    apps_dir = root / "Applications"
    if not apps_dir.is_dir():
        return [], outcomes

    removals: list[Path] = []
    try:
        entries = sorted(apps_dir.iterdir(), key=lambda p: p.name)
    except OSError as err:
        outcomes.append(
            TargetOutcome(
                category="xcode",
                target=str(apps_dir),
                status=CleanupStatus.FAILED,
                detail=str(err),
            )
        )
        return [], outcomes

    # Resolve all entries before deleting any, so symlinks to active Xcode stay protected.
    for entry in entries:
        name = entry.name
        if not (name.startswith(XCODE_BUNDLE_PREFIX) and name.endswith(XCODE_BUNDLE_SUFFIX)):
            continue
        resolved = _resolve_safe(entry)
        if entry in protected or resolved in protected:
            outcomes.append(
                TargetOutcome(
                    category="xcode",
                    target=str(entry),
                    status=CleanupStatus.SKIPPED,
                    detail="protected active/default Xcode bundle",
                )
            )
            continue
        removals.append(entry)

    return removals, outcomes


def _validated_android_env_paths(
    *,
    env: Mapping[str, str],
    root: Path,
    home: Path,
) -> list[Path]:
    root_resolved = _resolve_safe(root)
    home_resolved = _resolve_safe(home)
    paths: list[Path] = []
    for var in ("ANDROID_HOME", "ANDROID_SDK_ROOT"):
        raw = (env.get(var) or "").strip()
        if not raw:
            continue
        cand = Path(raw)
        if not cand.is_absolute():
            continue
        if root_resolved != Path("/") and not _is_within(cand, root_resolved):
            continue
        resolved = _resolve_safe(cand)
        if resolved == root_resolved or resolved == home_resolved:
            continue
        if len(resolved.parts) < MIN_ANDROID_ENV_PATH_PARTS:
            continue
        if "android" not in str(resolved).lower():
            continue
        paths.append(cand)
    return paths


def _collect_directory_children(directory: Path) -> list[Path]:
    if not directory.is_dir():
        return []
    try:
        return sorted(directory.iterdir(), key=lambda p: p.name)
    except OSError:
        return []


def _needs_sudo(path: Path, home_resolved: Path) -> bool:
    return not _is_within(_resolve_safe(path.parent), home_resolved)


def _dedupe_paths(paths: Sequence[Path]) -> list[Path]:
    unique: list[Path] = []
    seen: set[Path] = set()
    for p in paths:
        key = p if p.is_symlink() else _resolve_safe(p)
        if key not in seen:
            seen.add(key)
            unique.append(p)
    return unique


def free_hosted_macos_disk(
    *,
    env: Mapping[str, str] = os.environ,
    platform_name: str = sys.platform,
    root: Path = Path("/"),
    home: Path | None = None,
    dry_run: bool = False,
    run_cmd: CommandRunner = default_run_command,
    disk_usage: DiskUsageFn = default_disk_usage,
    remove_path: RemovePathFn | None = None,
    out: TextIO = sys.stdout,
) -> CleanupReport:
    """Clean unused preinstalled toolchains on GitHub-hosted macOS runners."""
    started = time.monotonic()
    runner_env = (env.get("RUNNER_ENVIRONMENT") or "").strip()
    if platform_name != ALLOWED_PLATFORM or runner_env != ALLOWED_RUNNER_ENVIRONMENT:
        reason = f"platform={platform_name!r}, RUNNER_ENVIRONMENT={runner_env!r}"
        print(f"hosted-macos-disk: skipped ({reason})", file=out, flush=True)
        return CleanupReport(
            executed=False,
            skip_reason=reason,
            dry_run=dry_run,
            before=None,
            after=None,
            categories=(),
            outcomes=(),
            elapsed_seconds=max(0.001, time.monotonic() - started),
        )

    resolved_root = _resolve_safe(root)
    if home is not None:
        resolved_home = _resolve_safe(home)
    elif resolved_root == Path("/"):
        resolved_home = _resolve_safe(Path(env["HOME"])) if env.get("HOME") else _resolve_safe(Path.home())
    else:
        resolved_home = resolved_root / "Users" / "runner"

    usage_probe = Path(env["GITHUB_WORKSPACE"]) if env.get("GITHUB_WORKSPACE") and Path(env["GITHUB_WORKSPACE"]).exists() else resolved_root
    temp_probe = Path(env["RUNNER_TEMP"]) if env.get("RUNNER_TEMP") and Path(env["RUNNER_TEMP"]).exists() else (resolved_root / "tmp")
    remover = remove_path or _make_default_remover(root=resolved_root, home=resolved_home, run_cmd=run_cmd)

    before = disk_usage(usage_probe)
    _print_df("before hosted macOS cleanup", (usage_probe, temp_probe, resolved_root), run_cmd, out)

    outcomes: list[TargetOutcome] = []
    categories: list[CategoryMetrics] = []

    def run_category(
        category: str,
        targets: Sequence[tuple[Path, bool]],
        pre_commands: Sequence[tuple[str, Sequence[str], int]] = (),
        initial_outcomes: Sequence[TargetOutcome] = (),
    ) -> None:
        cat_start = time.monotonic()
        cat_before = disk_usage(usage_probe)
        removed_count = 0
        failed_count = 0
        outcomes.extend(initial_outcomes)

        for label, cmd, timeout_s in pre_commands:
            if dry_run:
                outcomes.append(
                    TargetOutcome(category=category, target=label, status=CleanupStatus.DRY_RUN)
                )
                continue
            res = run_cmd(cmd, timeout_s)
            if res.returncode == 0:
                outcomes.append(
                    TargetOutcome(category=category, target=label, status=CleanupStatus.REMOVED)
                )
            else:
                # Best-effort: CoreSimulator service may not be booted or already empty.
                outcomes.append(
                    TargetOutcome(
                        category=category,
                        target=label,
                        status=CleanupStatus.SKIPPED,
                        detail=res.stderr.strip() or f"rc={res.returncode}",
                    )
                )

        for path, use_sudo in targets:
            if not _path_exists_or_symlink(path):
                continue
            if dry_run:
                outcomes.append(
                    TargetOutcome(category=category, target=str(path), status=CleanupStatus.DRY_RUN)
                )
                continue
            ok, detail = remover(path, use_sudo)
            if ok:
                removed_count += 1
                outcomes.append(
                    TargetOutcome(category=category, target=str(path), status=CleanupStatus.REMOVED)
                )
            else:
                failed_count += 1
                outcomes.append(
                    TargetOutcome(
                        category=category,
                        target=str(path),
                        status=CleanupStatus.FAILED,
                        detail=detail,
                    )
                )

        cat_after = disk_usage(usage_probe)
        reclaimed = max(0, cat_after.free_bytes - cat_before.free_bytes)
        elapsed = max(0.001, time.monotonic() - cat_start)
        metrics = CategoryMetrics(
            category=category,
            removed_count=removed_count,
            failed_count=failed_count,
            reclaimed_bytes=reclaimed,
            elapsed_seconds=elapsed,
        )
        categories.append(metrics)
        print(
            f"hosted-macos-disk [{category}]: removed={removed_count} failed={failed_count} "
            f"reclaimed=+{format_gib(reclaimed)} free={format_gib(cat_after.free_bytes)} ({elapsed:.1f}s)",
            file=out,
            flush=True,
        )

    # 1. Unused Xcode bundles (keep active `xcode-select -p` bundle, default Xcode.app, and CLT).
    xcode_targets, xcode_initial = _discover_unused_xcodes(root=resolved_root, run_cmd=run_cmd)
    run_category(
        "xcode",
        [(p, True) for p in xcode_targets],
        initial_outcomes=xcode_initial,
    )

    # 2. iOS/tvOS/watchOS/visionOS Simulator runtimes & Xcode caches.
    sim_targets = _dedupe_paths(
        [
            resolved_root / "Library" / "Developer" / "CoreSimulator" / "Images",
            resolved_root / "Library" / "Developer" / "CoreSimulator" / "Cryptex",
            resolved_home / "Library" / "Developer" / "CoreSimulator" / "Caches",
            resolved_home / "Library" / "Developer" / "CoreSimulator" / "Devices",
            resolved_home / "Library" / "Developer" / "Xcode" / "DerivedData",
            resolved_home / "Library" / "Developer" / "Xcode" / "Archives",
        ]
    )
    run_category(
        "simulators",
        [(p, _needs_sudo(p, resolved_home)) for p in sim_targets],
        pre_commands=(
            ("xcrun simctl delete all", ("xcrun", "simctl", "delete", "all"), SIMCTL_TIMEOUT_SECONDS),
            ("xcrun simctl runtime delete all", ("xcrun", "simctl", "runtime", "delete", "all"), SIMCTL_TIMEOUT_SECONDS),
        ),
    )

    # 3. Android SDK, NDKs, and emulator images.
    android_targets = _dedupe_paths(
        [
            *_validated_android_env_paths(env=env, root=resolved_root, home=resolved_home),
            resolved_home / "Library" / "Android" / "sdk",
            resolved_root / "usr" / "local" / "lib" / "android",
        ]
    )
    run_category(
        "android",
        [(p, _needs_sudo(p, resolved_home)) for p in android_targets],
    )

    # 4. .NET Core SDKs (unused by Rust CI).
    dotnet_targets = _dedupe_paths(
        [
            resolved_root / "usr" / "local" / "share" / "dotnet",
            resolved_home / ".dotnet",
        ]
    )
    run_category(
        "dotnet",
        [(p, _needs_sudo(p, resolved_home)) for p in dotnet_targets],
    )

    # 5. Preinstalled Java JDKs (unused by Rust CI).
    java_targets = _collect_directory_children(resolved_root / "Library" / "Java" / "JavaVirtualMachines")
    run_category("java", [(p, True) for p in java_targets])

    # 6. Preinstalled desktop browsers and webdrivers (Playwright runs on Linux only).
    browser_targets = _dedupe_paths(
        [
            resolved_root / "Applications" / "Google Chrome.app",
            resolved_root / "Applications" / "Firefox.app",
            resolved_root / "Applications" / "Microsoft Edge.app",
            resolved_root / "usr" / "local" / "share" / "chromedriver-mac-arm64",
            resolved_root / "usr" / "local" / "share" / "edge_driver",
        ]
    )
    run_category("browsers", [(p, True) for p in browser_targets])

    # 7. Pre-populated Homebrew download caches.
    cache_targets = _dedupe_paths(
        [
            resolved_home / "Library" / "Caches" / "Homebrew",
            resolved_root / "Library" / "Caches" / "Homebrew",
        ]
    )
    run_category(
        "caches",
        [(p, _needs_sudo(p, resolved_home)) for p in cache_targets],
    )

    after = disk_usage(usage_probe)
    _print_df("after hosted macOS cleanup", (usage_probe, temp_probe, resolved_root), run_cmd, out)

    total_elapsed = max(0.001, time.monotonic() - started)
    report = CleanupReport(
        executed=True,
        skip_reason=None,
        dry_run=dry_run,
        before=before,
        after=after,
        categories=tuple(categories),
        outcomes=tuple(outcomes),
        elapsed_seconds=total_elapsed,
    )

    per_cat = ", ".join(
        f"{c.category}=+{format_gib(c.reclaimed_bytes)} ({c.removed_count})"
        for c in report.categories
    )
    summary = (
        f"hosted-macos-disk: free {format_gib(before.free_bytes)} -> {format_gib(after.free_bytes)} "
        f"(reclaimed +{format_gib(report.reclaimed_bytes)} of {format_gib(after.total_bytes)}, "
        f"{total_elapsed:.1f}s; {per_cat})"
    )
    print(summary, file=out, flush=True)
    _append_step_summary(f"- {summary}", env)
    return report


def build_parser() -> argparse.ArgumentParser:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument(
        "--dry-run",
        action="store_true",
        help="report what would be removed without deleting files (still requires hosted macOS guard)",
    )
    return parser


def main(argv: Sequence[str] | None = None, env: Mapping[str, str] = os.environ) -> int:
    args = build_parser().parse_args(argv)
    free_hosted_macos_disk(env=env, dry_run=args.dry_run)
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
