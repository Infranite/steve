#!/usr/bin/env python3
"""Unit tests for `scripts/check-no-bridges.py`."""
from __future__ import annotations

import contextlib
import importlib.util
import io
import os
from pathlib import Path
import subprocess
import sys
import tempfile
import unittest
from unittest import mock

SCRIPT = Path(__file__).with_name("check-no-bridges.py")
spec = importlib.util.spec_from_file_location("check_no_bridges", SCRIPT)
assert spec is not None and spec.loader is not None
guard = importlib.util.module_from_spec(spec)
sys.modules[spec.name] = guard
spec.loader.exec_module(guard)

REPO_ROOT = Path(__file__).resolve().parents[1]

# Real additions the guard must catch (from 73a685824 and 31fd3c5d1, both added after the "No legacy" rule).
REAL_MISTAKES = (
    ("hub-rs/crates/steve-types/src/effort.rs", "    pub fn from_legacy_str(s: &str) -> Self {\n"),
    (
        "hub-rs/crates/steve-knowledge/src/memory_file.rs",
        'const LEGACY_HEADING_RULES_AND_PREFS: &str = "rules & preferences";\n',
    ),
    ("hub-rs/crates/steve-types/src/view.rs", '    #[serde(alias = "members")]\n'),
    ("ops/upgrade.py", "# Roll back the upgrade when the new Hub does not come up.\n"),
    ("web/src/hub.ts", "// older Hubs send `tag` instead of `tags`\n"),
    ("docs/deployment.md", "Before upgrading, rehearse the upgrade on a copy.\n"),
)

# Ordinary code that only looks similar.
NOT_COMPAT = (
    ("hub-rs/crates/steve-store/src/tx.rs", "    tx.rollback()?;\n"),
    ("hub-rs/crates/steve-acp/src/rpc.rs", "    let weak = Arc::downgrade(&conn);\n"),
    ("hub-rs/crates/steve-channels/src/membership.rs", "    let ch_weak = ch.downgrade();\n"),
    ("hub-rs/crates/steve-hub/src/plugins/index.rs", "    compatible_version: String,\n"),
    ("hub-rs/crates/steve-hub/src/check.rs", "    for incompat in &preflight.incompatible_harnesses {}\n"),
    ("hub-rs/crates/steve-store/src/db.rs", '    conn.execute_batch("PRAGMA legacy_alter_table=ON;")?;\n'),
    ("README.md", "Steve is pre-1.0 (`0.x`).\n"),
    ("hub-rs/crates/steve-store/src/views/items.rs", "            // older released card).\n"),
    ("web/src/keys.ts", "window.addEventListener('keydown', onKeyboard);\n"),
)


def git(root: Path, *args: str) -> None:
    subprocess.run(["git", *args], cwd=root, check=True, capture_output=True)


def write(root: Path, path: str, text: str) -> None:
    target = root / path
    target.parent.mkdir(parents=True, exist_ok=True)
    target.write_text(text, encoding="utf-8")


def run(root: Path, **env: str) -> tuple[int, str]:
    out = io.StringIO()
    with mock.patch.dict(os.environ, env, clear=False):
        for key in ("STEVE_GUARD_BLESS", "STEVE_GUARD_INIT"):
            if key not in env:
                os.environ.pop(key, None)
        with contextlib.redirect_stdout(out), contextlib.redirect_stderr(out):
            code = guard.main([str(root)])
    return code, out.getvalue()


class TempRepo:
    def __enter__(self) -> Path:
        self._tmp = tempfile.TemporaryDirectory()
        root = Path(self._tmp.name)
        git(root, "init", "-q")
        git(root, "config", "user.email", "test@example.invalid")
        git(root, "config", "user.name", "Test")
        write(root, "scripts/.keep", "")
        return root

    def __exit__(self, *exc: object) -> None:
        self._tmp.cleanup()


class CompatGuardTests(unittest.TestCase):
    def test_live_repository_matches_its_inventory(self) -> None:
        code, out = run(REPO_ROOT)
        self.assertEqual(code, 0, out)

    def test_real_past_mistakes_fail_and_name_the_fix(self) -> None:
        for path, line in REAL_MISTAKES:
            with self.subTest(path=path), TempRepo() as root:
                write(root, path, "fn current() {}\n")
                self.assertEqual(run(root, STEVE_GUARD_INIT="1")[0], 0)
                write(root, path, "fn current() {}\n" + line)
                code, out = run(root)
                self.assertEqual(code, 1, out)
                self.assertIn(f"{path}: 1 occurrences, inventory allows 0 (1 more than allowed; all occurrences listed)", out)
                self.assertIn("2: [", out)
                self.assertIn("No legacy or transition bridges", out)
                self.assertIn("move their count to the new path in scripts/check-no-bridges.txt", out)
                self.assertIn("deletes", out)

    def test_ordinary_code_is_not_counted(self) -> None:
        with TempRepo() as root:
            for path, line in NOT_COMPAT:
                write(root, path, line)
            self.assertEqual(guard.scan(root), {})

    def test_out_of_scope_and_test_code_and_marked_lines_are_not_counted(self) -> None:
        with TempRepo() as root:
            write(root, "docs/releases/0.9.0.md", "drops the legacy tables\n")
            write(root, "web/src/gen/Legacy.ts", "export type LegacyKind = 'a';\n")
            write(root, "web/src/thread.test.ts", "it('drops legacy rows', () => {});\n")
            write(root, "hub-rs/crates/steve-hub/tests/migration.rs", "fn legacy_rows_are_deleted() {}\n")
            write(root, "hub-rs/crates/steve-hub/src/upgrades/tests.rs", "fn legacy() {}\n")
            write(root, "hub-rs/crates/steve-core/src/testkit/mod.rs", "pub fn legacy_fixture() {}\n")
            write(
                root,
                "hub-rs/crates/steve-hub/src/lib.rs",
                "fn current() {}\n"
                "// the provider's own legacy_id field  bridge-guard-exception: third-party field name\n"
                "#[cfg(test)]\nmod tests {\n    fn legacy_rows_are_deleted() {}\n}\n",
            )
            write(
                root,
                "hub-rs/crates/steve-hub/src/wire/node_tools.rs",
                "fn current() {}\n#[cfg(test)]\npub(crate) mod tests {\n    const HOME: &str = \"test-dm-downgrade\";\n}\n",
            )
            self.assertEqual(guard.scan(root), {})

    def test_cfg_test_mod_declaration_keeps_scanning_following_production_code(self) -> None:
        with TempRepo() as root:
            write(
                root,
                "hub-rs/crates/steve-hub/src/upgrades/mod.rs",
                "#[cfg(test)]\n"
                "mod tests;\n"
                "\n"
                "pub fn prod_after_decl() {\n"
                "    // legacy after test mod declaration\n"
                "}\n",
            )
            write(
                root,
                "hub-rs/crates/steve-hub/src/wire/node_runtime.rs",
                "#[cfg(test)]\n"
                '#[path = "custom_tests.rs"]\n'
                "pub(crate) mod realtime_tests;\n"
                "fn after_attr_decl() { let _ = \"compat\"; }\n",
            )
            write(
                root,
                "hub-rs/crates/steve-hub/src/inline_decl.rs",
                "#[cfg(test)] mod tests;\n"
                "fn after_single_line_decl() { /* deprecated helper */ }\n",
            )
            found = guard.scan(root)
            self.assertEqual(
                {p: [(n, t) for n, t, _ in hits] for p, hits in found.items()},
                {
                    "hub-rs/crates/steve-hub/src/inline_decl.rs": [(2, "deprecated")],
                    "hub-rs/crates/steve-hub/src/upgrades/mod.rs": [(5, "legacy")],
                    "hub-rs/crates/steve-hub/src/wire/node_runtime.rs": [(4, "compat")],
                },
            )

    def test_cfg_test_inline_block_skips_only_block_and_scans_subsequent_production_code(self) -> None:
        with TempRepo() as root:
            write(
                root,
                "hub-rs/crates/steve-store/src/db.rs",
                "fn before_tests() {}\n"
                "#[cfg(test)]\n"
                "mod tests {\n"
                "    mod nested {\n"
                '        fn legacy_nested() { let _ = "}"; }\n'
                "    }\n"
                "    fn tricky_literals_and_comments() {\n"
                '        let _a = r#"multiline\n} end"#;\n'
                "        let _b = '}';\n"
                "        let _c = b'}';\n"
                "        // comment with }\n"
                "        /* nested /* } */ } */\n"
                "        let _d = \"legacy inside test\";\n"
                "    }\n"
                "}\n"
                "pub fn tune_sqlite() {\n"
                "    // legacy after inline test block\n"
                "}\n"
                "#[cfg(test)] mod trailing_empty { fn legacy_in_single_line() {} }\n"
                "pub fn after_single_line_inline() {\n"
                "    let _s = r#\"\n"
                "#[cfg(test)]\n"
                "mod fake_in_raw_string;\n"
                '"#;\n'
                "    // compat after fake cfg in raw string\n"
                "}\n",
            )
            found = guard.scan(root)
            self.assertEqual(
                {p: [(n, t) for n, t, _ in hits] for p, hits in found.items()},
                {
                    "hub-rs/crates/steve-store/src/db.rs": [
                        (18, "legacy"),
                        (26, "compat"),
                    ]
                },
            )

    def test_ratchet_is_one_way(self) -> None:
        with TempRepo() as root:
            path = "hub-rs/crates/steve-store/src/db.rs"
            write(root, path, "// legacy a\n// legacy b\n")
            self.assertEqual(run(root, STEVE_GUARD_INIT="1")[0], 0)
            inventory = (root / guard.INVENTORY).read_text()
            self.assertIn(f"2 {path}\n", inventory)

            write(root, path, "// legacy a\n")
            self.assertEqual(run(root)[0], 0, "a lower count passes without editing the inventory")

            write(root, path, "// legacy a\n// legacy b\n// legacy c\n")
            code, out = run(root)
            self.assertEqual(code, 1, out)
            self.assertIn(f"{path}: 3 occurrences, inventory allows 2 (1 more than allowed; all occurrences listed)", out)
            self.assertIn("1: [legacy]", out)
            self.assertIn("3: [legacy]", out)
            self.assertEqual(run(root, STEVE_GUARD_BLESS="1")[0], 1, "BLESS cannot loosen")
            self.assertIn(f"2 {path}\n", (root / guard.INVENTORY).read_text())

            write(root, path, "// legacy a\n")
            self.assertEqual(run(root, STEVE_GUARD_BLESS="1")[0], 0)
            self.assertIn(f"1 {path}\n", (root / guard.INVENTORY).read_text())

            write(root, path, "")
            self.assertEqual(run(root, STEVE_GUARD_BLESS="1")[0], 0)
            self.assertNotIn(path, (root / guard.INVENTORY).read_text())

    def test_new_untracked_file_fails_locally(self) -> None:
        with TempRepo() as root:
            self.assertEqual(run(root, STEVE_GUARD_INIT="1")[0], 0)
            write(root, "web/src/compat.ts", "export const compatShim = 1;\n")
            code, out = run(root)
            self.assertEqual(code, 1, out)
            self.assertIn("web/src/compat.ts", out)

    def test_init_and_bless_rules(self) -> None:
        with TempRepo() as root:
            self.assertEqual(run(root)[0], 2, "a missing inventory is an error, not a pass")
            self.assertEqual(run(root, STEVE_GUARD_BLESS="1")[0], 2, "BLESS cannot create an inventory")
            self.assertEqual(run(root, STEVE_GUARD_INIT="1")[0], 0)
            self.assertEqual(run(root, STEVE_GUARD_INIT="1")[0], 2, "INIT never overwrites")
            self.assertEqual(run(root, STEVE_GUARD_INIT="1", STEVE_GUARD_BLESS="1")[0], 2)


if __name__ == "__main__":
    unittest.main()
