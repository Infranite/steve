#!/bin/sh
# The boundary and release-script checks CI and release workflows share across platforms:
# in the `scripts` job on Linux, the `rust-build-macos` job (.github/workflows/ci.yml),
# and the release build gate (.github/workflows/release.yml). One list, so platforms cannot drift.
set -eu
python3 scripts/check-public-boundary.py
python3 scripts/test-public-boundary.py
python3 scripts/check-read-side-guard.py
python3 scripts/test-check-read-side-guard.py
python3 scripts/check-no-bridges.py
python3 scripts/test-check-no-bridges.py
python3 scripts/format-locales.py --check
python3 scripts/test-format-locales.py
python3 scripts/test-github-asset.py
python3 scripts/test-package-release.py
python3 packaging/homebrew/test-sync.py
python3 scripts/test-install-nextest.py
python3 scripts/test-affected.py
python3 ops/test-backup-external.py
python3 ops/test-cut-release.py
python3 ops/test-check-migration-lock.py
bash ops/check-migration-lock.sh "$@"
python3 scripts/test-nextest-summary.py
python3 scripts/test-nextest-partitions.py
python3 scripts/test-slim-nextest-archive.py
python3 scripts/test-download-ci-artifact.py
python3 scripts/test-skip-rust-jobs.py
python3 scripts/test-ci-changes.py
python3 scripts/test-select-macos-runner.py
python3 scripts/test-macos-runner-watchdog.py
python3 scripts/test-free-hosted-macos-disk.py
python3 scripts/test-setup-self-hosted-python.py
python3 scripts/test-setup-self-hosted-rust.py
python3 scripts/test-self-hosted-local-archive.py
python3 scripts/test-prune-self-hosted-cache.py
python3 scripts/test-rerun-unacquired.py
python3 scripts/test-ci-workflow.py
