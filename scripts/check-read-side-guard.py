#!/usr/bin/env python3
"""Guard that the retired aggregate read-side route, cursor header, and assembly stay deleted.

Runs unconditionally in `scripts/ci-script-checks.sh` (all PRs including non-web and
release-notes-only PRs, plus `main` and release builds) so path-gated CI skips never bypass
this repository-wide contract.
"""
from __future__ import annotations

from pathlib import Path
import subprocess
import sys

# The Apple migration is deferred. Published release notes and applied migrations are immutable.
HISTORICAL_ALLOWLIST: tuple[str, ...] = (
    "apple/Packages/SteveClientKit/Sources/SteveClientKit/HubClientAPI.swift",
    "apple/Packages/SteveClientKit/Tests/SteveClientKitTests/SteveClientKitTests.swift",
    "docs/releases/0.2.98.md",
    "hub-rs/crates/steve-store/migrations/004.sql",
)

# Split literals so this guard never matches itself under `git grep`.
DELETED_LITERALS: tuple[str, ...] = (
    "api/" + "state",
    "x-steve-" + "cursor",
    "compute_" + "state",
    "[\"']/sta" + "te[\"']",
)


def check_repo(repo_root: Path) -> tuple[bool, list[str], str]:
    """Run `git grep` across tracked and untracked non-ignored files in `repo_root`.

    Returns `(ok, matched_files, error_message)`.
    """
    cmd = [
        "git",
        "grep",
        "-I",
        "-l",
        "--untracked",
        "--exclude-standard",
        "-E",
        "|".join(DELETED_LITERALS),
        "--",
        *(f":(exclude){path}" for path in HISTORICAL_ALLOWLIST),
    ]
    proc = subprocess.run(cmd, cwd=repo_root, capture_output=True, text=True, check=False)
    if proc.returncode == 1:
        return True, [], ""
    if proc.returncode == 0:
        matches = [line for line in proc.stdout.splitlines() if line.strip()]
        return False, matches, ""
    detail = (proc.stderr or proc.stdout or f"git grep exited {proc.returncode}").strip()
    return False, [], detail


def main(argv: list[str] | None = None) -> int:
    repo_root = Path(argv[0]).resolve() if argv else Path(__file__).resolve().parents[1]
    ok, matches, err = check_repo(repo_root)
    if ok:
        return 0
    if matches:
        print(
            "✗ retired read-side aggregate route/cursor/assembly literal found outside historical allowlist:",
            file=sys.stderr,
        )
        for path in matches:
            print(f"  - {path}", file=sys.stderr)
        return 1
    print(f"✗ read-side guard failed: {err}", file=sys.stderr)
    return 1


if __name__ == "__main__":
    raise SystemExit(main(sys.argv[1:]))
