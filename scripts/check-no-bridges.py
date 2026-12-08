#!/usr/bin/env python3
"""One-way ratchet against compatibility code: legacy readers, aliases, rekeying, downgrade and rollback paths.

Steve supports only the current data shape and the current version ("No legacy or transition bridges" in
AGENTS.md). Agents keep adding small bridges anyway, each local and reasonable-looking: a `from_legacy_str`
reader, a heading kept "for old files", a serde alias, an upgrade rehearsal. This guard counts the words such
code is named with, per file, in production code and maintainer docs. Existing occurrences are inventoried
in `check-no-bridges.txt`; a new file with occurrences or a higher count fails, a lower count passes.

    python3 scripts/check-no-bridges.py                      check (CI and local run the same command)
    STEVE_GUARD_BLESS=1 python3 scripts/check-no-bridges.py  tighten the inventory to the current counts
    STEVE_GUARD_INIT=1 python3 scripts/check-no-bridges.py   create a missing inventory

A word that names something other than Steve compatibility (a third party's own field, a security
"downgrade") may stay when the line carries `bridge-guard-exception: <reason>`.
"""
from __future__ import annotations

import os
from pathlib import Path
import re
import subprocess
import sys

INVENTORY = "scripts/check-no-bridges.txt"
EXCEPTION_MARKER = "bridge-guard-exception:"

# Tracked files scanned. Tests, generated bindings, published release notes and applied migrations are not.
SCOPE = (
    "hub-rs/crates/*/src/**",
    "web/src/**",
    "ops/**",
    "scripts/**",
    "packaging/**",
    "docs/*.md",
    "README.md",
    "CONTRIBUTING.md",
    "AGENTS.md",
)
EXCLUDE = (
    "web/src/gen/**",
    "**/*.test.*",
    "**/tests/**",
    "**/tests.rs",
    "**/*_tests.rs",
    "**/testkit.rs",
    "**/testkit/**",
    "**/test-*.py",
    "**/test_*.py",
    "scripts/check-no-bridges.py",
    INVENTORY,
)
TEXT_SUFFIXES = {".rs", ".ts", ".tsx", ".js", ".mjs", ".py", ".sh", ".md", ".rb", ".toml", ".json", ".sql", ".css"}

TERMS: dict[str, re.Pattern[str]] = {
    name: re.compile(pattern, re.IGNORECASE)
    for name, pattern in (
        ("legacy", r"legacy(?!_alter_table)"),  # SQLite's own PRAGMA name is not ours
        ("compat", r"(?<!in)compat(?!ib)"),  # compat, schema_compat; not "compatible" or "incompat"
        ("backward-compatible", r"backwards?[\s_-]*compatib"),
        ("rekey", r"(?<![a-z])re-?key(?!board)"),
        ("downgrade", r"(?<![:.])downgrad"),  # not Rust's Arc::downgrade(&x) or x.downgrade() (Weak pointers)
        ("rehearsal", r"rehears"),
        (
            "version rollback",
            r"rollback[\s_-]?(?:macos|linux)|auto[\s_-]?rollback"
            r"|roll(?:s|ed|ing)?[\s_-]back\s+(?:the\s+|an?\s+)?(?:upgrade|release|version|install)",
        ),
        ("serde alias", r"#\[serde\([^\]]*\balias\s*="),
        (
            "older versions",
            r"\bpre-(?:v\d+|0)\.\d+|\bolder\s+(?:hub|node|client|release|version|build|install(?:ation)?)s?\b",
        ),  # not "pre-1.0" or "older released ..."
        ("deprecated", r"deprecat"),
    )
}

FIX = """\
Steve supports only the current data shape and the current version ("No legacy or transition bridges" in
AGENTS.md). Do not add readers, aliases, rewrites or rekeying for old data, keys, protocols or clients, and
no downgrade, rollback or upgrade-rehearsal paths. When a shape changes, write the migration so it deletes
what no longer fits (dependent rows cascade, references to independent entities become NULL), and delete the
old code path in the same change. Remove the added compatibility occurrences rather than renaming them (all
occurrences in each flagged file are listed above). When only moving existing inventoried lines (renaming or
splitting a file), move their count to the new path in scripts/check-no-bridges.txt in the same change so
reviewers see the move in the diff. If a word names something that is not Steve compatibility (a third party's
own field, a security "downgrade", intentional plugin version rollback), keep it and put
`bridge-guard-exception: <reason>` on that line."""


def tracked_files(repo: Path) -> list[str]:
    # Untracked files count too, so a local run catches a new file before it is added.
    cmd = [
        "git", "ls-files", "-z", "--cached", "--others", "--exclude-standard", "--",
        *(f":(glob){p}" for p in SCOPE),
        *(f":(exclude,glob){p}" for p in EXCLUDE),
    ]
    out = subprocess.run(cmd, cwd=repo, capture_output=True, check=True).stdout.decode()
    return sorted({p for p in out.split("\0") if p and Path(p).suffix in TEXT_SUFFIXES})


# `mod tests {`, `pub mod tests {`, `pub(crate) mod tests;`, `mod r#gen;`.
TEST_MODULE = re.compile(r"^(?:pub(?:\([^)]*\))?\s+)?mod\s+(?:r#)?[A-Za-z_][A-Za-z0-9_]*\b")
CLOSING_BRACE = re.compile(r"\}(?:\s*//.*)?$")


def _indent(line: str) -> str:
    return line[: len(line) - len(line.lstrip(" \t"))]


def _start_mod(line: str, after_mod: str) -> tuple[str, str]:
    """Skip an external `#[cfg(test)] mod x;` or locate the closing `}` by `cargo fmt` indentation."""
    code = after_mod.split("//", 1)[0].strip()
    if code.endswith(";") or ("{" in code and code.endswith("}")):
        return "scan", ""
    if "{" in code:
        return "skip_inline", _indent(line)
    return "await_brace", _indent(line)


def production_lines(path: str, text: str) -> list[tuple[int, str]]:
    """Numbered lines to scan, skipping `#[cfg(test)] mod` declarations and `cargo fmt` inline blocks."""
    lines = text.splitlines()
    if not path.endswith(".rs"):
        return list(enumerate(lines, 1))

    out: list[tuple[int, str]] = []
    pending: list[tuple[int, str]] = []
    attr_brackets = 0
    mode = "scan"  # "scan" | "pending_attr" | "await_brace" | "skip_inline"
    skip_indent = ""

    for number, line in enumerate(lines, 1):
        stripped = line.strip()

        if mode == "skip_inline":
            if _indent(line) == skip_indent and CLOSING_BRACE.fullmatch(line[len(skip_indent) :].rstrip()):
                mode, skip_indent = "scan", ""
            continue

        if mode == "await_brace":
            code = line.split("//", 1)[0].strip()
            if code.endswith(";") or ("{" in code and code.endswith("}")):
                mode, skip_indent = "scan", ""
            elif "{" in code:
                mode, skip_indent = "skip_inline", _indent(line)
            continue

        if mode == "pending_attr":
            code = line.split("//", 1)[0].strip()
            if attr_brackets > 0:
                pending.append((number, line))
                attr_brackets += code.count("[") - code.count("]")
                continue
            if not code or stripped.startswith("#["):
                pending.append((number, line))
                if stripped.startswith("#["):
                    attr_brackets += code.count("[") - code.count("]")
                continue
            if TEST_MODULE.match(stripped):
                pending.clear()
                mode, skip_indent = _start_mod(line, stripped)
                continue
            out.extend(pending)
            pending.clear()
            mode = "scan"

        if stripped.startswith("#[cfg(test)]"):
            after = stripped[len("#[cfg(test)]") :].strip()
            after_code = after.split("//", 1)[0].strip()
            if not after_code:
                pending.append((number, line))
                mode = "pending_attr"
                attr_brackets = 0
                continue
            if TEST_MODULE.match(after_code):
                mode, skip_indent = _start_mod(line, after)
                continue

        out.append((number, line))

    if pending:
        out.extend(pending)
    return out


def scan(repo: Path) -> dict[str, list[tuple[int, str, str]]]:
    """Per file: (line number, term, line) for every occurrence."""
    found: dict[str, list[tuple[int, str, str]]] = {}
    for path in tracked_files(repo):
        try:
            text = (repo / path).read_text(encoding="utf-8")
        except (OSError, UnicodeDecodeError):
            continue
        for number, line in production_lines(path, text):
            if EXCEPTION_MARKER in line:
                continue
            for term, pattern in TERMS.items():
                for _ in pattern.finditer(line):
                    found.setdefault(path, []).append((number, term, line.strip()))
    return found


def read_inventory(path: Path) -> dict[str, int]:
    counts = {}
    for line in path.read_text(encoding="utf-8").splitlines():
        if not line.strip() or line.startswith("#"):
            continue
        count, name = line.split(maxsplit=1)
        counts[name] = int(count)
    return counts


def write_inventory(path: Path, counts: dict[str, int]) -> None:
    header = (
        "# Existing compatibility words per file, counted by scripts/check-no-bridges.py.\n"
        "# One-way: new files and higher counts fail; tighten with STEVE_GUARD_BLESS=1 after removing code.\n"
    )
    body = "".join(f"{n} {name}\n" for name, n in sorted(counts.items()) if n)
    path.write_text(header + body, encoding="utf-8")


def main(argv: list[str] | None = None) -> int:
    repo = Path(argv[0]).resolve() if argv else Path(__file__).resolve().parents[1]
    bless = os.environ.get("STEVE_GUARD_BLESS") == "1"
    init = os.environ.get("STEVE_GUARD_INIT") == "1"
    if bless and init:
        print("check-no-bridges: use STEVE_GUARD_INIT=1 or STEVE_GUARD_BLESS=1, not both", file=sys.stderr)
        return 2
    inventory = repo / INVENTORY
    found = scan(repo)
    counts = {path: len(hits) for path, hits in found.items()}
    if init:
        if inventory.exists():
            print(f"check-no-bridges: {INVENTORY} exists; STEVE_GUARD_INIT only creates a missing one", file=sys.stderr)
            return 2
        write_inventory(inventory, counts)
        print(f"check-no-bridges: created {INVENTORY} ({sum(counts.values())} in {len(counts)} files)")
        return 0
    if not inventory.exists():
        print(f"check-no-bridges: {INVENTORY} is missing; create it with STEVE_GUARD_INIT=1", file=sys.stderr)
        return 2
    baseline = read_inventory(inventory)
    grown = {path: n for path, n in counts.items() if n > baseline.get(path, 0)}
    if grown:
        print("check-no-bridges: new compatibility code", file=sys.stderr)
        for path, n in sorted(grown.items()):
            allowed = baseline.get(path, 0)
            extra = n - allowed
            print(
                f"  {path}: {n} occurrences, inventory allows {allowed}"
                f" ({extra} more than allowed; all occurrences listed)",
                file=sys.stderr,
            )
            for number, term, line in found[path]:
                print(f"    {number}: [{term}] {line[:160]}", file=sys.stderr)
        print(FIX, file=sys.stderr)
        return 1
    if bless:
        write_inventory(inventory, counts)
        print(f"check-no-bridges: tightened {INVENTORY} to {sum(counts.values())} in {len(counts)} files")
    return 0


if __name__ == "__main__":
    raise SystemExit(main(sys.argv[1:]))
