#!/usr/bin/env python3
"""Classify changed repository paths for CI path gating (`changes` job in `.github/workflows/ci.yml`).

    python3 scripts/ci-changes.py        (in the CI workflow, on a push or a pull request)

Determines which job groups a pull request (or `main` push for `browser-extended`) affects,
inspecting both `filename` and `previous_filename` (for renames) and always failing closed to
running everything on any API error, missing base, empty diff, or truncated compare response.

Safety invariants:
- `pull_request` may skip unaffected job groups (`rust`, `web`, `web_dist`, `postgres`,
  `release_check`, `apple`) based on verified cross-directory dependencies.
- `push` (e.g. `main`) always sets `rust=true`, `postgres=true`, `release_check=true`,
  `apple=true`, and `web_dist=true` (full verification on every merged commit unless
  `skip-rust-jobs.py` proves only `docs/releases/` changed on top of a passed base commit);
  only `web` (controlling `browser-extended`) reflects changed paths on `push`.
- Changing `.github/workflows/ci.yml`, `scripts/ci-changes.py`, or `scripts/skip-rust-jobs.py`
  triggers every job group.
"""
from __future__ import annotations

from dataclasses import dataclass
import json
import os
import re
import sys
import time
from typing import Iterable
import urllib.error
import urllib.request

MAX_COMPARE_FILES = 300  # GitHub compare API caps at 300 files; larger diffs fail closed.
MAX_PR_FILES = 3000  # GitHub /pulls/{n}/files hard-caps responses at 3000 files; larger PRs fail closed.
NET_TIMEOUT = 30
API_TRIES = 3
API_RETRY_SLEEP = 2

# Changes to CI gating itself always trigger every job group.
WORKFLOW_GATE_EXACT: tuple[str, ...] = (
    ".github/workflows/ci.yml",
    "scripts/ci-changes.py",
    "scripts/skip-rust-jobs.py",
)

# Rust workspace tests (`rust-build-linux`, `rust-test-linux`, `rust-linux`).
# `web/src/gen/` is checked by `steve-types` and `steve-harness-spec` golden tests.
# `scripts/select-macos-runner.py` produces `linux_shards` consumed by `rust-test-linux`.
RUST_PREFIXES: tuple[str, ...] = (
    "hub-rs/",
    "web/src/gen/",
)
RUST_EXACT: tuple[str, ...] = (
    ".github/actions/setup-rust-toolchain/action.yml",
    "scripts/download-ci-artifact.py",
    "scripts/install-ci-zsh.sh",
    "scripts/install-nextest.py",
    "scripts/github_asset.py",
    "scripts/nextest-partitions.py",
    "scripts/nextest-summary.py",
    "scripts/package-release.py",
    "scripts/select-macos-runner.py",
    "scripts/self-hosted-local-archive.py",
    "scripts/setup-self-hosted-rust.sh",
    "scripts/slim-nextest-archive.py",
)

# PostgreSQL storage contract (`cargo test -p steve-store --lib -- --ignored postgres_contract`).
# Covers `steve-store` and its exact transitive workspace dependencies plus workspace manifests.
POSTGRES_PREFIXES: tuple[str, ...] = (
    "hub-rs/crates/steve-store/",
    "hub-rs/crates/steve-store-sqlite/",
    "hub-rs/crates/steve-types/",
    "hub-rs/crates/steve-node-api/",
    "hub-rs/crates/steve-channel-api/",
)
POSTGRES_EXACT: tuple[str, ...] = (
    ".github/actions/setup-rust-toolchain/action.yml",
    "hub-rs/Cargo.toml",
    "hub-rs/Cargo.lock",
)

# Web type checks, unit tests, and Playwright browser tests (`web`, `browser-extended`).
# Includes brand assets (`web/test/steve-logo.test.mjs`) and exact Rust source/schema files
# read directly by `web/test/*.test.mjs`.
WEB_PREFIXES: tuple[str, ...] = (
    "web/",
    "docs/assets/brand/",
    "hub-rs/crates/steve-types/",
)
WEB_EXACT: tuple[str, ...] = (
    "package.json",
    "package-lock.json",
    "hub-rs/crates/steve-harness-spec/src/builtins.toml",
    "hub-rs/crates/steve-mcp/src/tools.json",
    "hub-rs/crates/steve-channels/src/respond.rs",
    "hub-rs/crates/steve-channels/src/outbound.rs",
    "hub-rs/crates/steve-core/src/workflow_run.rs",
)

# Linux release-pipeline check (`release-check`: builds Hub/Node/CLI/keyhelper + packages & verifies).
# Includes root `LICENSE` (`scripts/package-release.py`) plus Vite/public bundle inputs verified on packaging.
RELEASE_CHECK_PREFIXES: tuple[str, ...] = (
    "hub-rs/",
    "packaging/",
    "web/public/",
)
RELEASE_CHECK_EXACT: tuple[str, ...] = (
    ".github/actions/setup-rust-toolchain/action.yml",
    "LICENSE",
    "web/vite.config.ts",
    "scripts/package-release.py",
    "scripts/github_asset.py",
    "ops/test-release-identity.py",
)

# Apple Swift tests and macOS/iOS app builds (`apple`).
APPLE_PREFIXES: tuple[str, ...] = ("apple/",)
APPLE_EXACT: tuple[str, ...] = ("scripts/build-apple-client.sh",)

NEXT_LINK_RE = re.compile(r'<([^>]+)>;\s*rel="next"')


@dataclass(frozen=True)
class ChangeFlags:
    rust: bool
    web: bool
    web_dist: bool
    postgres: bool
    release_check: bool
    apple: bool

    @classmethod
    def all_true(cls) -> "ChangeFlags":
        return cls(
            rust=True,
            web=True,
            web_dist=True,
            postgres=True,
            release_check=True,
            apple=True,
        )

    def to_output_lines(self) -> list[str]:
        def fmt(val: bool) -> str:
            return "true" if val else "false"

        return [
            f"rust={fmt(self.rust)}",
            f"web={fmt(self.web)}",
            f"web_dist={fmt(self.web_dist)}",
            f"postgres={fmt(self.postgres)}",
            f"release_check={fmt(self.release_check)}",
            f"apple={fmt(self.apple)}",
        ]


def _matches(path: str, prefixes: tuple[str, ...], exact: tuple[str, ...]) -> bool:
    return path in exact or any(path.startswith(prefix) for prefix in prefixes)


def classify_paths(paths: Iterable[str], *, event_name: str) -> ChangeFlags:
    """Classify a non-empty set of changed paths into CI job group flags."""
    unique = [p for p in paths if p]
    if not unique:
        return ChangeFlags.all_true()

    if any(p in WORKFLOW_GATE_EXACT for p in unique):
        return ChangeFlags.all_true()

    web = any(_matches(p, WEB_PREFIXES, WEB_EXACT) for p in unique)
    if event_name == "push":
        return ChangeFlags(
            rust=True,
            web=web,
            web_dist=True,
            postgres=True,
            release_check=True,
            apple=True,
        )
    if event_name != "pull_request":
        return ChangeFlags.all_true()

    rust = any(_matches(p, RUST_PREFIXES, RUST_EXACT) for p in unique)
    postgres = any(_matches(p, POSTGRES_PREFIXES, POSTGRES_EXACT) for p in unique)
    release_check = any(_matches(p, RELEASE_CHECK_PREFIXES, RELEASE_CHECK_EXACT) for p in unique)
    apple = any(_matches(p, APPLE_PREFIXES, APPLE_EXACT) for p in unique)
    web_dist = web or release_check or apple
    return ChangeFlags(
        rust=rust,
        web=web,
        web_dist=web_dist,
        postgres=postgres,
        release_check=release_check,
        apple=apple,
    )


def extract_paths(files: object) -> list[str]:
    """Extract both current `filename` and rename `previous_filename` from GitHub file entries."""
    if not isinstance(files, list) or not files:
        raise ValueError("GitHub returned no changed files")
    out: list[str] = []
    for item in files:
        if not isinstance(item, dict):
            raise ValueError("unexpected file entry")
        for key in ("filename", "previous_filename"):
            val = item.get(key)
            if isinstance(val, str) and val:
                out.append(val)
    if not out:
        raise ValueError("GitHub returned empty path list")
    return out


def api_client(token: str | None, *, tries: int = API_TRIES, sleep=time.sleep, opener=urllib.request.urlopen):
    def get(url: str) -> tuple[object, str]:
        req = urllib.request.Request(
            url,
            headers={
                "Accept": "application/vnd.github+json",
                "X-GitHub-Api-Version": "2022-11-28",
                **({"Authorization": f"Bearer {token}"} if token else {}),
            },
        )
        for left in reversed(range(tries)):
            try:
                with opener(req, timeout=NET_TIMEOUT) as resp:
                    link = resp.headers.get("Link") or ""
                    return json.load(resp), link
            except urllib.error.HTTPError as err:
                if err.code < 500 or not left:
                    raise
            except OSError:
                if not left:
                    raise
            sleep(API_RETRY_SLEEP)
        raise RuntimeError("unreachable")

    return get


def fetch_pr_paths(
    get,
    api_base: str,
    repository: str,
    pr_number: int,
    *,
    expected_changed_files: int | None = None,
) -> list[str]:
    """Paginate every changed file on a pull request (including rename old names); fail closed if truncated."""
    if isinstance(expected_changed_files, int) and expected_changed_files >= MAX_PR_FILES:
        raise ValueError(f"pull request changed_files ({expected_changed_files}) reached {MAX_PR_FILES} API limit")
    url: str | None = f"{api_base.rstrip('/')}/repos/{repository}/pulls/{pr_number}/files?per_page=100"
    paths: list[str] = []
    entry_count = 0
    while url:
        page, link = get(url)
        paths.extend(extract_paths(page))
        assert isinstance(page, list)
        entry_count += len(page)
        if entry_count >= MAX_PR_FILES:
            raise ValueError(f"pull request file listing reached {MAX_PR_FILES} API limit")
        m = NEXT_LINK_RE.search(link)
        url = m.group(1) if m else None
    if not paths:
        raise ValueError("pull request has no changed files")
    if isinstance(expected_changed_files, int) and entry_count < expected_changed_files:
        raise ValueError(
            f"pull request reported {expected_changed_files} changed files but API returned only {entry_count}"
        )
    return paths


def fetch_push_paths(get, api_base: str, repository: str, before: str | None, sha: str) -> list[str]:
    """Read changed files for a push via GitHub compare API; fail closed on missing base or 300+ files."""
    if not before or set(before) == {"0"}:
        raise ValueError("push has no valid base commit")
    url = f"{api_base.rstrip('/')}/repos/{repository}/compare/{before}...{sha}"
    payload, _ = get(url)
    if not isinstance(payload, dict):
        raise ValueError("unexpected compare payload")
    files = payload.get("files")
    if not isinstance(files, list) or not files:
        raise ValueError("compare returned no files")
    if len(files) >= MAX_COMPARE_FILES:
        raise ValueError(f"compare reached {len(files)} file limit")
    return extract_paths(files)


def main(argv=None, env=os.environ, get=None) -> int:
    del argv
    event_name = env.get("GITHUB_EVENT_NAME", "")
    reason = "classified changed paths"
    try:
        with open(env["GITHUB_EVENT_PATH"], encoding="utf-8") as f:
            event = json.load(f)
        repository = env["GITHUB_REPOSITORY"]
        api_base = env.get("GITHUB_API_URL", "https://api.github.com")
        client = get or api_client(env.get("GITHUB_TOKEN"))
        if event_name == "pull_request":
            pr = event.get("pull_request")
            if not isinstance(pr, dict) or not isinstance(pr.get("number"), int):
                raise ValueError("missing pull_request.number in event")
            raw_changed = pr.get("changed_files")
            expected = raw_changed if isinstance(raw_changed, int) and not isinstance(raw_changed, bool) else None
            paths = fetch_pr_paths(client, api_base, repository, pr["number"], expected_changed_files=expected)
            flags = classify_paths(paths, event_name=event_name)
        elif event_name == "push":
            paths = fetch_push_paths(client, api_base, repository, event.get("before"), env["GITHUB_SHA"])
            flags = classify_paths(paths, event_name=event_name)
        else:
            flags = ChangeFlags.all_true()
            reason = f"event {event_name!r} runs all jobs"
    except (OSError, ValueError, KeyError, TypeError, AttributeError) as err:
        flags = ChangeFlags.all_true()
        reason = f"failed closed ({type(err).__name__}: {err})"

    lines = flags.to_output_lines()
    print(f"CI path classification ({event_name or 'unknown'}): {' '.join(lines)} [{reason}]")
    if out := env.get("GITHUB_OUTPUT"):
        with open(out, "a", encoding="utf-8") as f:
            for line in lines:
                f.write(f"{line}\n")
    return 0


if __name__ == "__main__":
    sys.exit(main())
