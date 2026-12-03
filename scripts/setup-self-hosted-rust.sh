#!/bin/sh
# Select an already-installed pinned Rust toolchain locally on self-hosted macOS runners
# without network fetches (`dtolnay/rust-toolchain` queries the channel manifest online).
#
# Fails closed on invalid `RUST_TOOLCHAIN` input. When `rustup`, the pinned toolchain, or any
# requested component is missing locally, emits `used_local=false` to `$GITHUB_OUTPUT` and
# exits 0 so the workflow falls back cleanly to `dtolnay/rust-toolchain`.
set -eu

emit_used_local() {
  if [ -n "${GITHUB_OUTPUT:-}" ]; then
    printf 'used_local=%s\n' "$1" >> "$GITHUB_OUTPUT"
  fi
}

if [ -z "${RUST_TOOLCHAIN:-}" ]; then
  echo "✗ RUST_TOOLCHAIN is required" >&2
  exit 1
fi

case "$RUST_TOOLCHAIN" in
  *[[:space:][:cntrl:]]*)
    echo "✗ RUST_TOOLCHAIN must not contain whitespace or control characters" >&2
    exit 1
    ;;
esac

rustup_bin=$(command -v rustup 2>/dev/null || true)
if [ -z "$rustup_bin" ]; then
  if [ -n "${CARGO_HOME:-}" ]; then
    cargo_home="${CARGO_HOME%/}"
  elif [ -n "${HOME:-}" ]; then
    cargo_home="${HOME%/}/.cargo"
  else
    cargo_home=""
  fi
  if [ -n "$cargo_home" ]; then
    cand="${cargo_home}/bin/rustup"
    if [ -x "$cand" ] && [ ! -d "$cand" ]; then
      rustup_bin="$cand"
      PATH="${cargo_home}/bin:${PATH}"
      export PATH
    fi
  fi
fi

if [ -z "$rustup_bin" ] || [ ! -x "$rustup_bin" ] || [ -d "$rustup_bin" ]; then
  emit_used_local false
  echo "self-hosted-rust: rustup not found locally; falling back to action"
  exit 0
fi

# Structured exit-code check: confirm the pinned toolchain is locally installed and runnable.
if ! "$rustup_bin" run "$RUST_TOOLCHAIN" rustc --version >/dev/null 2>&1; then
  emit_used_local false
  echo "self-hosted-rust: toolchain $RUST_TOOLCHAIN not installed locally; falling back to action"
  exit 0
fi

# Verify every requested component is already installed locally before skipping the action.
reqs=""
if [ -n "${RUST_COMPONENTS:-}" ]; then
  reqs=$(printf '%s' "$RUST_COMPONENTS" | tr ',' ' ')
fi
if [ -n "$reqs" ]; then
  if ! installed=$("$rustup_bin" component list --toolchain "$RUST_TOOLCHAIN" --installed 2>/dev/null); then
    emit_used_local false
    echo "self-hosted-rust: failed to list installed components for $RUST_TOOLCHAIN; falling back to action"
    exit 0
  fi
  for comp in $reqs; do
    found=0
    while IFS= read -r line; do
      set -- $line
      entry="${1:-}"
      case "$entry" in
        "$comp"|"$comp"-*)
          found=1
          break
          ;;
      esac
    done <<EOF
$installed
EOF
    if [ "$found" -ne 1 ]; then
      emit_used_local false
      echo "self-hosted-rust: component '$comp' not installed for $RUST_TOOLCHAIN; falling back to action"
      exit 0
    fi
  done
fi

if ! "$rustup_bin" default "$RUST_TOOLCHAIN" >/dev/null 2>&1; then
  emit_used_local false
  echo "self-hosted-rust: failed to set rustup default $RUST_TOOLCHAIN; falling back to action"
  exit 0
fi

rustup_dir=$(dirname "$rustup_bin")
if [ -n "${GITHUB_PATH:-}" ]; then
  printf '%s\n' "$rustup_dir" >> "$GITHUB_PATH"
fi
if [ -n "${GITHUB_ENV:-}" ]; then
  printf 'RUSTUP_TOOLCHAIN=%s\n' "$RUST_TOOLCHAIN" >> "$GITHUB_ENV"
fi

emit_used_local true
summary="self-hosted-rust: toolchain=${RUST_TOOLCHAIN} components=${RUST_COMPONENTS:-none} used_local=true rustup=${rustup_bin}"
echo "$summary"
if [ -n "${GITHUB_STEP_SUMMARY:-}" ]; then
  printf -- '- %s\n' "$summary" >> "$GITHUB_STEP_SUMMARY" || true
fi
