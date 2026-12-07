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
    "**/test-*.py",
    "**/test_*.py",
    "scripts/check-no-bridges.py",
    INVENTORY,
)
TEXT_SUFFIXES = {".rs", ".ts", ".tsx", ".js", ".mjs", ".py", ".sh", ".md", ".rb", ".toml", ".json", ".sql", ".css"}

# Each term is split so this file never matches itself.
TERMS: dict[str, re.Pattern[str]] = {
    name: re.compile(pattern, re.IGNORECASE)
    for name, pattern in (
        ("legacy", "leg" + r"acy(?!_alter_table)"),  # SQLite's own PRAGMA name is not ours
        ("compat", r"(?<!in)com" + r"pat(?!ib)"),  # compat, schema_compat; not "compatible" or "incompat"
        ("backward-compatible", r"backwards?[\s_-]*" + "com" + "patib"),
        ("rekey", r"(?<![a-z])re-?" + "key(?!board)"),
        ("downgrade", r"(?<![:.])down" + "grad"),  # not Rust's Arc::downgrade(&x) or x.downgrade() (Weak pointers)
        ("rehearsal", "rehe" + "ars"),
        (
            "version rollback",
            r"roll" + r"back[\s_-]?(?:macos|linux)|auto[\s_-]?roll" + r"back"
            + r"|roll(?:s|ed|ing)?[\s_-]back\s+(?:the\s+|an?\s+)?(?:upgrade|release|version|install)",
        ),
        ("serde alias", r"#\[serde\([^\]]*\b" + "ali" + r"as\s*="),
        ("older versions", r"\bpre-(?:v\d+|0)\.\d+|\bolder\s+(?:hub|node|client|release|version|build|install)"),  # not "pre-1.0"
        ("deprecated", "depre" + "cat"),
    )
}

FIX = """\
Steve supports only the current data shape and the current version ("No legacy or transition bridges" in
AGENTS.md). Do not add readers, aliases, rewrites or rekeying for old data, keys, protocols or clients, and
no downgrade, rollback or upgrade-rehearsal paths. When a shape changes, write the migration so it deletes
what no longer fits (dependent rows cascade, references to independent entities become NULL), and delete the
old code path in the same change. Remove the new occurrences above rather than renaming them.
If a word names something that is not Steve compatibility (a third party's own field, a security
"downgrade"), keep it and put `bridge-guard-exception: <reason>` on that line."""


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
RAW_STRING_START = re.compile(r'(?:[bc])?r(#*)"')
CHAR_LITERAL = re.compile(r"'(?:\\(?:.|x[0-9a-fA-F]{2}|u\{[0-9a-fA-F_]+\})|[^'\\])'")


class _RustLexState:
    def __init__(self) -> None:
        self.block_comment_depth = 0
        self.in_string = False
        self.raw_hashes: int | None = None


def _scan_rust_line(line: str, state: _RustLexState) -> tuple[str, list[str]]:
    """Strip comments and literals while maintaining lexer state across lines."""
    code: list[str] = []
    delims: list[str] = []
    i = 0
    n = len(line)
    while i < n:
        if state.raw_hashes is not None:
            if line[i] == '"':
                end = i + 1 + state.raw_hashes
                if end <= n and line[i + 1 : end] == "#" * state.raw_hashes:
                    state.raw_hashes = None
                    i = end
                    continue
            i += 1
            continue
        if state.in_string:
            if line[i] == "\\":
                i += 2
                continue
            if line[i] == '"':
                state.in_string = False
            i += 1
            continue
        if state.block_comment_depth > 0:
            if line.startswith("/*", i):
                state.block_comment_depth += 1
                i += 2
            elif line.startswith("*/", i):
                state.block_comment_depth -= 1
                i += 2
            else:
                i += 1
            continue

        ch = line[i]
        if line.startswith("//", i):
            break
        if line.startswith("/*", i):
            state.block_comment_depth += 1
            i += 2
            continue

        prev = line[i - 1] if i > 0 else ""
        at_token_start = i == 0 or not (prev.isalnum() or prev == "_")
        if at_token_start:
            raw_m = RAW_STRING_START.match(line, i)
            if raw_m:
                state.raw_hashes = len(raw_m.group(1))
                code.append(" ")
                i = raw_m.end()
                continue
            if ch in ("b", "c") and i + 1 < n and line[i + 1] == '"':
                state.in_string = True
                code.append(" ")
                i += 2
                continue
            if ch == "b" and i + 1 < n and line[i + 1] == "'":
                char_m = CHAR_LITERAL.match(line, i + 1)
                if char_m:
                    code.append(" ")
                    i = char_m.end()
                    continue
        if ch == '"':
            state.in_string = True
            code.append(" ")
            i += 1
            continue
        if ch == "'" and (at_token_start or prev != "'"):
            char_m = CHAR_LITERAL.match(line, i)
            if char_m:
                code.append(" ")
                i = char_m.end()
                continue

        code.append(ch)
        if ch in "{};[]":
            delims.append(ch)
        i += 1
    return "".join(code), delims


def _step_mod_body(delims: list[str], mode: str, brace_depth: int) -> tuple[str, int]:
    """Advance past a `#[cfg(test)] mod` declaration (`;`) or balanced inline block (`{ ... }`)."""
    for ch in delims:
        if mode == "await_mod_body":
            if ch == ";":
                return "scan", 0
            if ch == "{":
                mode = "skip_inline"
                brace_depth = 1
        elif mode == "skip_inline":
            if ch == "{":
                brace_depth += 1
            elif ch == "}":
                brace_depth -= 1
                if brace_depth == 0:
                    return "scan", 0
    return mode, brace_depth


def production_lines(path: str, text: str) -> list[tuple[int, str]]:
    """Numbered lines to scan, skipping `#[cfg(test)] mod` declarations and inline blocks."""
    lines = text.splitlines()
    if not path.endswith(".rs"):
        return list(enumerate(lines, 1))

    state = _RustLexState()
    out: list[tuple[int, str]] = []
    pending: list[tuple[int, str]] = []
    attr_brackets = 0
    mode = "scan"  # "scan" | "pending_attr" | "await_mod_body" | "skip_inline"
    brace_depth = 0

    for idx, line in enumerate(lines):
        number = idx + 1
        code, delims = _scan_rust_line(line, state)
        stripped = code.strip()

        if mode in ("await_mod_body", "skip_inline"):
            mode, brace_depth = _step_mod_body(delims, mode, brace_depth)
            continue

        if mode == "pending_attr":
            if attr_brackets > 0:
                pending.append((number, line))
                attr_brackets += delims.count("[") - delims.count("]")
                continue
            if not stripped or stripped.startswith("#["):
                pending.append((number, line))
                if stripped.startswith("#["):
                    attr_brackets += delims.count("[") - delims.count("]")
                continue
            if TEST_MODULE.match(stripped):
                pending.clear()
                mode, brace_depth = _step_mod_body(delims, "await_mod_body", 0)
                continue
            out.extend(pending)
            pending.clear()
            mode = "scan"

        if stripped.startswith("#[cfg(test)]"):
            after = stripped[len("#[cfg(test)]") :].strip()
            if not after:
                pending.append((number, line))
                mode = "pending_attr"
                attr_brackets = 0
                continue
            if TEST_MODULE.match(after):
                mode, brace_depth = _step_mod_body(delims, "await_mod_body", 0)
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
            print(f"  {path}: {n} occurrences, inventory allows {baseline.get(path, 0)}", file=sys.stderr)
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
