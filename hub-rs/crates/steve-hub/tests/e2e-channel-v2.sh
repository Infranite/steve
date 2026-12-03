#!/usr/bin/env bash
# Isolated end-to-end verification of channel.v2 Bot live-turn cards + DelegatedUser
# same-thread key-node appends against a REAL isolated steve-hub instance and two fake
# channel.v2 plugins over real Unix Domain Sockets (NDJSON JSON-RPC 2.0 + SMV2).
#
# Strict isolation guarantees:
# - Never touches ~/.steve* (snapshots mtime if present and verifies it is unchanged).
# - Never uses port 8440 (each scenario binds ephemeral 127.0.0.1:0 and asserts port != 8440).
# - Forbids all outbound real-host network calls (STEVE_FORBID_REAL_HOSTS=1).
#
# Usage:
#   hub-rs/crates/steve-hub/tests/e2e-channel-v2.sh
#   hub-rs/crates/steve-hub/tests/e2e-channel-v2.sh [test_filter]
set -euo pipefail

SELF_DIR="$(cd "$(dirname "$0")" && pwd)"
REPO_ROOT="$(cd "$SELF_DIR/../../../.." && pwd)"
HUB_MANIFEST="$REPO_ROOT/hub-rs/Cargo.toml"

REAL_STEVE_DIR="${HOME:-}/.steve"
before_mtime=""
if [ -n "${HOME:-}" ] && [ -e "$REAL_STEVE_DIR" ]; then
  before_mtime="$(stat -f '%m' "$REAL_STEVE_DIR" 2>/dev/null || stat -c '%Y' "$REAL_STEVE_DIR" 2>/dev/null || true)"
fi

ISOLATED_TMP="$(mktemp -d -t steve-channel-v2-e2e)"
cleanup() {
  rm -rf -- "$ISOLATED_TMP"
}
trap cleanup EXIT

# Clear any ambient Hub env vars so the harness can never inherit a production port or home.
unset STEVE_HOME STEVE_PORT STEVE_HOST STEVE_PUBLIC_URL STEVE_METRICS_LISTEN || true
export STEVE_FORBID_REAL_HOSTS=1

echo "==> Isolated channel.v2 E2E (real steve-hub + real UDS wire fake plugins)"
echo "    repo:         $REPO_ROOT"
echo "    scratch dir:  $ISOLATED_TMP (auto-cleaned on exit)"
echo "    isolation:    ephemeral 127.0.0.1:0 (never 8440), temp STEVE_HOME (never ~/.steve)"

filter="${1:-}"
if [ -n "$filter" ]; then
  cargo test \
    --manifest-path "$HUB_MANIFEST" \
    -p steve-hub \
    --test channel_v2_e2e_wired \
    "$filter" \
    -- --nocapture --test-threads=1
else
  cargo test \
    --manifest-path "$HUB_MANIFEST" \
    -p steve-hub \
    --test channel_v2_e2e_wired \
    -- --nocapture --test-threads=1
fi

if [ -n "$before_mtime" ] && [ -e "$REAL_STEVE_DIR" ]; then
  after_mtime="$(stat -f '%m' "$REAL_STEVE_DIR" 2>/dev/null || stat -c '%Y' "$REAL_STEVE_DIR" 2>/dev/null || true)"
  if [ "$before_mtime" != "$after_mtime" ]; then
    echo "ERROR: $REAL_STEVE_DIR mtime changed during isolated E2E run ($before_mtime -> $after_mtime)" >&2
    exit 1
  fi
fi

echo "==> channel.v2 isolated E2E PASSED (zero impact on 8440 / ~/.steve)"
