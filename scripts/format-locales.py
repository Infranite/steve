#!/usr/bin/env python3
"""Format and validate flat crate locale JSON catalogs with sorted keys.

Keys are sorted in Unicode codepoint order (`sort_keys=True`), which matches
Rust's `BTreeMap<String, String>` / `str::cmp` and does not depend on the host
locale. Keeping locale catalogs canonically sorted reduces merge conflicts when
parallel pull requests add translation keys.

Usage:
    python3 scripts/format-locales.py                      # format all crate locale JSON files
    python3 scripts/format-locales.py --check              # verify order & formatting (CI mode)
    python3 scripts/format-locales.py --resolve-conflicts  # 3-way key merge conflicted locale JSONs during rebase/merge
    python3 scripts/format-locales.py path/to.json         # format or check specific file(s)
"""
from __future__ import annotations

import argparse
from dataclasses import dataclass
from enum import Enum
import json
from pathlib import Path, PurePosixPath
import subprocess
import sys
from typing import Sequence

DEFAULT_LOCALE_GLOB = "hub-rs/crates/*/locales/*.json"
JSON_INDENT = 2
JSON_SEPARATORS = (",", ": ")
DEFAULT_ENCODING = "utf-8"
FIX_COMMAND = "python3 scripts/format-locales.py"

EXIT_OK = 0
EXIT_CHECK_FAILED = 1
EXIT_NO_FILES = 2


class IssueKind(str, Enum):
    IO_ERROR = "io_error"
    INVALID_UTF8 = "invalid_utf8"
    INVALID_JSON = "invalid_json"
    DUPLICATE_KEY = "duplicate_key"
    INVALID_ROOT = "invalid_root"
    INVALID_VALUE = "invalid_value"
    UNSORTED_KEYS = "unsorted_keys"
    UNFORMATTED = "unformatted"
    MERGE_CONFLICT = "merge_conflict"


FIXABLE_KINDS = frozenset({IssueKind.UNSORTED_KEYS, IssueKind.UNFORMATTED})


@dataclass(frozen=True)
class LocaleIssue:
    path: Path
    kind: IssueKind
    message: str


@dataclass(frozen=True)
class FileResult:
    path: Path
    changed: bool
    key_count: int
    issue: LocaleIssue | None = None


class LocaleFormatError(Exception):
    def __init__(self, issue: LocaleIssue) -> None:
        super().__init__(issue.message)
        self.issue = issue


def default_repo_root() -> Path:
    return Path(__file__).resolve().parents[1]


def discover_locale_files(root: Path) -> list[Path]:
    """Return every crate locale JSON catalog under `root`, sorted by path."""
    return sorted(p for p in root.glob(DEFAULT_LOCALE_GLOB) if p.is_file())


def parse_locale_json(text: str, path: Path) -> tuple[list[str], dict[str, str]]:
    """Parse a flat `string -> string` JSON object, rejecting duplicate keys."""
    duplicates: list[str] = []

    def reject_duplicates(pairs: list[tuple[str, object]]) -> dict[str, object]:
        seen: set[str] = set()
        out: dict[str, object] = {}
        for key, value in pairs:
            if key in seen:
                duplicates.append(key)
            else:
                seen.add(key)
            out[key] = value
        return out

    try:
        parsed = json.loads(text, object_pairs_hook=reject_duplicates)
    except json.JSONDecodeError as exc:
        raise LocaleFormatError(
            LocaleIssue(
                path=path,
                kind=IssueKind.INVALID_JSON,
                message=f"invalid JSON at line {exc.lineno}, column {exc.colno}: {exc.msg}",
            )
        ) from exc

    if not isinstance(parsed, dict):
        raise LocaleFormatError(
            LocaleIssue(
                path=path,
                kind=IssueKind.INVALID_ROOT,
                message=f"top-level JSON value must be an object, got {type(parsed).__name__}",
            )
        )

    if duplicates:
        unique = sorted(set(duplicates))
        rendered = ", ".join(repr(k) for k in unique)
        raise LocaleFormatError(
            LocaleIssue(
                path=path,
                kind=IssueKind.DUPLICATE_KEY,
                message=f"duplicate JSON key(s): {rendered}",
            )
        )

    entries: dict[str, str] = {}
    for key, value in parsed.items():
        if not isinstance(value, str):
            raise LocaleFormatError(
                LocaleIssue(
                    path=path,
                    kind=IssueKind.INVALID_VALUE,
                    message=f"key {key!r} must map to a string, got {type(value).__name__}",
                )
            )
        entries[key] = value

    return list(entries.keys()), entries


def render_locale_json(entries: dict[str, str]) -> str:
    """Serialize `entries` in canonical sorted UTF-8 JSON with a trailing LF."""
    return (
        json.dumps(
            entries,
            indent=JSON_INDENT,
            separators=JSON_SEPARATORS,
            ensure_ascii=False,
            sort_keys=True,
        )
        + "\n"
    )


def first_out_of_order(keys: Sequence[str]) -> tuple[str, str] | None:
    """Return the first adjacent `(prev, curr)` pair where `prev > curr`, or `None`."""
    for prev, curr in zip(keys, keys[1:]):
        if prev > curr:
            return (prev, curr)
    return None


def describe_format_mismatch(raw_text: str) -> str:
    if "\r" in raw_text:
        return "uses CRLF or CR line endings instead of LF"
    if not raw_text.endswith("\n"):
        return "missing trailing newline"
    if raw_text.endswith("\n\n"):
        return "extra trailing blank line(s)"
    return "non-canonical JSON formatting (expected 2-space indent, UTF-8 without unnecessary \\u escapes)"


def process_file(path: Path, *, check: bool) -> FileResult:
    """Validate and check or format a single locale JSON file."""
    try:
        raw_bytes = path.read_bytes()
    except OSError as exc:
        return FileResult(
            path=path,
            changed=False,
            key_count=0,
            issue=LocaleIssue(path=path, kind=IssueKind.IO_ERROR, message=str(exc)),
        )

    try:
        raw_text = raw_bytes.decode(DEFAULT_ENCODING)
    except UnicodeDecodeError as exc:
        return FileResult(
            path=path,
            changed=False,
            key_count=0,
            issue=LocaleIssue(
                path=path,
                kind=IssueKind.INVALID_UTF8,
                message=f"invalid UTF-8 at byte {exc.start}: {exc.reason}",
            ),
        )

    try:
        raw_keys, entries = parse_locale_json(raw_text, path)
    except LocaleFormatError as exc:
        return FileResult(path=path, changed=False, key_count=0, issue=exc.issue)

    canonical_text = render_locale_json(entries)
    canonical_bytes = canonical_text.encode(DEFAULT_ENCODING)

    if raw_bytes == canonical_bytes:
        return FileResult(path=path, changed=False, key_count=len(entries))

    if check:
        out_of_order = first_out_of_order(raw_keys)
        if out_of_order is not None:
            prev, curr = out_of_order
            issue = LocaleIssue(
                path=path,
                kind=IssueKind.UNSORTED_KEYS,
                message=f"keys out of order ({prev!r} precedes {curr!r})",
            )
        else:
            issue = LocaleIssue(
                path=path,
                kind=IssueKind.UNFORMATTED,
                message=describe_format_mismatch(raw_text),
            )
        return FileResult(path=path, changed=False, key_count=len(entries), issue=issue)

    try:
        path.write_bytes(canonical_bytes)
    except OSError as exc:
        return FileResult(
            path=path,
            changed=False,
            key_count=len(entries),
            issue=LocaleIssue(path=path, kind=IssueKind.IO_ERROR, message=str(exc)),
        )

    return FileResult(path=path, changed=True, key_count=len(entries))


def display_path(path: Path, root: Path) -> str:
    try:
        return path.resolve().relative_to(root.resolve()).as_posix()
    except ValueError:
        return path.as_posix()


def is_locale_relpath(rel: str) -> bool:
    parts = PurePosixPath(rel).parts
    return (
        len(parts) == 5
        and parts[0] == "hub-rs"
        and parts[1] == "crates"
        and bool(parts[2])
        and parts[3] == "locales"
        and parts[4].endswith(".json")
    )


def merge_locale_maps(
    base: dict[str, str],
    ours: dict[str, str],
    theirs: dict[str, str],
) -> tuple[dict[str, str], list[str]]:
    """Deterministic 3-way semantic merge for flat `string -> string` locale maps.

    Returns `(merged, conflicting_keys)`. Any key modified divergently by both
    sides (including edit-vs-delete or add-vs-add with different values) is
    reported in `conflicting_keys` so callers fail closed without data loss.
    """
    merged: dict[str, str] = {}
    conflicts: list[str] = []
    for key in sorted(set(base) | set(ours) | set(theirs)):
        b = base.get(key)
        o = ours.get(key)
        t = theirs.get(key)
        if o == t:
            if o is not None:
                merged[key] = o
        elif o == b:
            if t is not None:
                merged[key] = t
        elif t == b:
            if o is not None:
                merged[key] = o
        else:
            conflicts.append(key)
    return merged, conflicts


def _git_unmerged_locale_files(root: Path) -> list[str]:
    proc = subprocess.run(
        ["git", "-C", str(root), "diff", "--name-only", "--diff-filter=U"],
        capture_output=True,
        text=True,
        check=False,
    )
    if proc.returncode != 0:
        msg = proc.stderr.strip() or f"git diff exited with {proc.returncode}"
        raise LocaleFormatError(LocaleIssue(path=root, kind=IssueKind.IO_ERROR, message=msg))
    return sorted(line.strip() for line in proc.stdout.splitlines() if is_locale_relpath(line.strip()))


def _git_read_stage(root: Path, stage: int, rel: str) -> bytes | None:
    proc = subprocess.run(
        ["git", "-C", str(root), "show", f":{stage}:{rel}"],
        capture_output=True,
        check=False,
    )
    return proc.stdout if proc.returncode == 0 else None


def _parse_stage_bytes(raw: bytes, path: Path, label: str) -> dict[str, str]:
    try:
        text = raw.decode(DEFAULT_ENCODING)
    except UnicodeDecodeError as exc:
        raise LocaleFormatError(
            LocaleIssue(
                path=path,
                kind=IssueKind.INVALID_UTF8,
                message=f"{label}: invalid UTF-8 at byte {exc.start}: {exc.reason}",
            )
        ) from exc
    _, entries = parse_locale_json(text, path)
    return entries


def resolve_conflict_file(root: Path, rel: str) -> LocaleIssue | None:
    """Resolve a git-conflicted locale JSON file using stages :1:/:2:/:3:."""
    target = root / rel
    ours_raw = _git_read_stage(root, 2, rel)
    theirs_raw = _git_read_stage(root, 3, rel)
    if ours_raw is None or theirs_raw is None:
        return LocaleIssue(
            path=target,
            kind=IssueKind.MERGE_CONFLICT,
            message="missing :2: or :3: git index stage (modify/delete or not conflicted); resolve manually",
        )
    base_raw = _git_read_stage(root, 1, rel)

    try:
        base = _parse_stage_bytes(base_raw, target, "base(:1:)") if base_raw is not None else {}
        ours = _parse_stage_bytes(ours_raw, target, "ours(:2:)")
        theirs = _parse_stage_bytes(theirs_raw, target, "theirs(:3:)")
    except LocaleFormatError as exc:
        return exc.issue

    merged, conflicts = merge_locale_maps(base, ours, theirs)
    if conflicts:
        keys = ", ".join(repr(k) for k in conflicts)
        return LocaleIssue(
            path=target,
            kind=IssueKind.MERGE_CONFLICT,
            message=f"divergent edits on key(s) {keys}; resolve manually then run {FIX_COMMAND}",
        )

    canonical_bytes = render_locale_json(merged).encode(DEFAULT_ENCODING)
    try:
        target.write_bytes(canonical_bytes)
    except OSError as exc:
        return LocaleIssue(path=target, kind=IssueKind.IO_ERROR, message=str(exc))
    return None


def build_parser() -> argparse.ArgumentParser:
    parser = argparse.ArgumentParser(
        description="Format or verify alphabetical key order in crate locale JSON catalogs."
    )
    mode = parser.add_mutually_exclusive_group()
    mode.add_argument(
        "--check",
        action="store_true",
        help="verify sorting and formatting without modifying files (exit 1 on any issue)",
    )
    mode.add_argument(
        "--resolve-conflicts",
        action="store_true",
        help="3-way key-level merge conflicted crate locale JSON files during git rebase/merge",
    )
    parser.add_argument(
        "--root",
        type=Path,
        default=None,
        help="repository root for auto-discovering crate locale JSON files (default: repo root)",
    )
    parser.add_argument(
        "paths",
        nargs="*",
        type=Path,
        help="optional explicit locale JSON file path(s) to format, check, or resolve",
    )
    return parser


def _run_resolve_conflicts(root: Path, explicit_paths: Sequence[Path]) -> int:
    if explicit_paths:
        rels: list[str] = []
        for p in explicit_paths:
            try:
                rels.append(p.resolve().relative_to(root.resolve()).as_posix())
            except ValueError:
                print(f"{p.as_posix()}: path must lie inside --root ({root})", file=sys.stderr)
                return EXIT_CHECK_FAILED
    else:
        try:
            rels = _git_unmerged_locale_files(root)
        except LocaleFormatError as exc:
            print(f"{display_path(exc.issue.path, root)}: {exc.issue.message}", file=sys.stderr)
            return EXIT_CHECK_FAILED

    if not rels:
        print("No conflicted locale JSON files found.")
        return EXIT_OK

    issues: list[LocaleIssue] = []
    resolved: list[str] = []
    for rel in rels:
        issue = resolve_conflict_file(root, rel)
        if issue is not None:
            issues.append(issue)
        else:
            resolved.append(rel)

    if issues:
        for issue in issues:
            print(f"{display_path(issue.path, root)}: {issue.message}", file=sys.stderr)
        if resolved:
            print(
                f"Resolved {len(resolved)} file(s), but {len(issues)} file(s) still require manual resolution.",
                file=sys.stderr,
            )
        return EXIT_CHECK_FAILED

    print(
        f"Resolved {len(resolved)} conflicted locale JSON file(s). "
        "Inspect with `git diff`, then stage and continue your rebase/merge."
    )
    return EXIT_OK


def main(argv: Sequence[str] | None = None) -> int:
    args = build_parser().parse_args(argv)
    root = args.root if args.root is not None else default_repo_root()

    if args.resolve_conflicts:
        return _run_resolve_conflicts(root, args.paths)

    if args.paths:
        targets = list(args.paths)
    else:
        targets = discover_locale_files(root)
        if not targets:
            print(
                f"error: no locale JSON files found matching {DEFAULT_LOCALE_GLOB!r} under {root}",
                file=sys.stderr,
            )
            return EXIT_NO_FILES

    results = [process_file(path, check=args.check) for path in targets]
    issues = [r.issue for r in results if r.issue is not None]

    if issues:
        for issue in issues:
            rel = display_path(issue.path, root)
            print(f"{rel}: {issue.message}", file=sys.stderr)
        if args.check and any(issue.kind in FIXABLE_KINDS for issue in issues):
            print(f"Run: {FIX_COMMAND}", file=sys.stderr)
        return EXIT_CHECK_FAILED

    total = len(results)
    if args.check:
        print(f"OK: {total} locale JSON file(s) are sorted and canonically formatted.")
        return EXIT_OK

    changed = sum(1 for r in results if r.changed)
    if changed:
        print(f"Formatted {changed} of {total} locale JSON file(s).")
    else:
        print(f"All {total} locale JSON file(s) already formatted.")
    return EXIT_OK


if __name__ == "__main__":
    raise SystemExit(main())
