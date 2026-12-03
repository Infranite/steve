#!/bin/sh
# Select a verified local Python 3.13+ interpreter on self-hosted macOS runners without `sudo`
# or writing to `/Users/runner/hostedtoolcache`.
#
# Why this exists:
# `actions/setup-python@v5` unconditionally hardcodes `AGENT_TOOLSDIRECTORY=/Users/runner/hostedtoolcache`
# on macOS (`src/setup-python.ts`) and its `actions/python-versions` macOS ARM64 installer script
# runs `sudo installer -pkg ... -target /` (`installers/macos-pkg-setup-template.sh`), both of which
# fail on a non-root self-hosted macOS runner.
#
# Resolution order (preferring exact Python 3.13, falling back to verified >= 3.13):
# 1. Explicit `STEVE_SELF_HOSTED_PYTHON` override (must be >= 3.13).
# 2. Pre-populated `$RUNNER_TOOL_CACHE/Python/3.13.*/{arm64,x64}/bin/python3` (if any).
# 3. Standard local Python 3.13 installs (Homebrew `/opt/homebrew/opt/python@3.13/libexec/bin/python3`,
#    `/opt/homebrew/bin/python3.13`, `/usr/local/opt/python@3.13/libexec/bin/python3`,
#    `/usr/local/bin/python3.13`, and `python3.13` on PATH).
# 4. Fallback: `python3` on PATH ONLY if >= 3.13 (rejecting Apple's 3.9 `/usr/bin/python3`).
#
# Prepends the chosen interpreter to `$GITHUB_PATH` (via an isolated shim dir under `$RUNNER_TEMP`
# so other tools on PATH are never reordered, or directly for a venv containing `pyvenv.cfg`).
set -eu

REQUIRED_MAJOR=3
REQUIRED_MINOR=13

probe_version() {
  cand="$1"
  if [ ! -x "$cand" ] || [ -d "$cand" ]; then
    return 1
  fi
  "$cand" -c 'import sys; sys.stdout.write("%d.%d.%d\n" % sys.version_info[:3])' 2>/dev/null
}

version_is_exact_target() {
  ver="$1"
  major=$(printf '%s' "$ver" | cut -d. -f1)
  minor=$(printf '%s' "$ver" | cut -d. -f2)
  [ "$major" = "$REQUIRED_MAJOR" ] && [ "$minor" = "$REQUIRED_MINOR" ]
}

version_meets_minimum() {
  ver="$1"
  major=$(printf '%s' "$ver" | cut -d. -f1)
  minor=$(printf '%s' "$ver" | cut -d. -f2)
  case "$major" in ''|*[!0-9]*) return 1 ;; esac
  case "$minor" in ''|*[!0-9]*) return 1 ;; esac
  if [ "$major" -gt "$REQUIRED_MAJOR" ]; then
    return 0
  fi
  [ "$major" -eq "$REQUIRED_MAJOR" ] && [ "$minor" -ge "$REQUIRED_MINOR" ]
}

chosen=""
chosen_version=""
exact_match=0

try_exact() {
  cand="$1"
  if [ -n "$chosen" ] || [ -z "$cand" ]; then
    return 0
  fi
  ver=$(probe_version "$cand" || true)
  if [ -n "$ver" ] && version_is_exact_target "$ver"; then
    chosen="$cand"
    chosen_version="$ver"
    exact_match=1
  fi
}

try_minimum() {
  cand="$1"
  if [ -n "$chosen" ] || [ -z "$cand" ]; then
    return 0
  fi
  ver=$(probe_version "$cand" || true)
  if [ -n "$ver" ] && version_meets_minimum "$ver"; then
    chosen="$cand"
    chosen_version="$ver"
    if version_is_exact_target "$ver"; then
      exact_match=1
    fi
  fi
}

# 1. Explicit operator override (`STEVE_SELF_HOSTED_PYTHON`): fail fast if invalid or too old.
if [ -n "${STEVE_SELF_HOSTED_PYTHON:-}" ]; then
  override="$STEVE_SELF_HOSTED_PYTHON"
  ver=$(probe_version "$override" || true)
  if [ -z "$ver" ] || ! version_meets_minimum "$ver"; then
    echo "✗ STEVE_SELF_HOSTED_PYTHON=$override is not an executable Python >= ${REQUIRED_MAJOR}.${REQUIRED_MINOR} (detected: ${ver:-none})" >&2
    exit 1
  fi
  chosen="$override"
  chosen_version="$ver"
  if version_is_exact_target "$ver"; then
    exact_match=1
  fi
fi

# 2. Pre-populated runner toolcache (`$RUNNER_TOOL_CACHE/Python/3.13.*`).
if [ -z "$chosen" ] && [ -n "${RUNNER_TOOL_CACHE:-}" ] && [ -d "$RUNNER_TOOL_CACHE/Python" ]; then
  for dir in "$RUNNER_TOOL_CACHE"/Python/"${REQUIRED_MAJOR}.${REQUIRED_MINOR}".*/arm64/bin "$RUNNER_TOOL_CACHE"/Python/"${REQUIRED_MAJOR}.${REQUIRED_MINOR}".*/x64/bin; do
    if [ -x "$dir/python3" ]; then
      try_exact "$dir/python3"
    fi
  done
fi

# 3. Standard deterministic Python 3.13 locations (overridable via `STEVE_SELF_HOSTED_PYTHON_SEARCH_DIRS` in tests).
if [ -z "$chosen" ]; then
  if [ "${STEVE_SELF_HOSTED_PYTHON_SEARCH_DIRS+set}" = "set" ]; then
    old_ifs=$IFS
    IFS=:
    for dir in $STEVE_SELF_HOSTED_PYTHON_SEARCH_DIRS; do
      IFS=$old_ifs
      if [ -n "$dir" ]; then
        try_exact "$dir/python${REQUIRED_MAJOR}.${REQUIRED_MINOR}"
        try_exact "$dir/python3"
      fi
      IFS=:
    done
    IFS=$old_ifs
  else
    for cand in \
      "/opt/homebrew/opt/python@${REQUIRED_MAJOR}.${REQUIRED_MINOR}/libexec/bin/python3" \
      "/opt/homebrew/bin/python${REQUIRED_MAJOR}.${REQUIRED_MINOR}" \
      "/usr/local/opt/python@${REQUIRED_MAJOR}.${REQUIRED_MINOR}/libexec/bin/python3" \
      "/usr/local/bin/python${REQUIRED_MAJOR}.${REQUIRED_MINOR}"; do
      try_exact "$cand"
    done
  fi
fi

# 4. Exact `python3.13` on PATH.
if [ -z "$chosen" ]; then
  path_py313=$(command -v "python${REQUIRED_MAJOR}.${REQUIRED_MINOR}" 2>/dev/null || true)
  try_exact "$path_py313"
fi

# 5. Fallback: `python3` in search dirs or on PATH if >= 3.13 (never Apple's 3.9).
if [ -z "$chosen" ]; then
  if [ "${STEVE_SELF_HOSTED_PYTHON_SEARCH_DIRS+set}" = "set" ]; then
    old_ifs=$IFS
    IFS=:
    for dir in $STEVE_SELF_HOSTED_PYTHON_SEARCH_DIRS; do
      IFS=$old_ifs
      if [ -n "$dir" ]; then
        try_minimum "$dir/python3"
      fi
      IFS=:
    done
    IFS=$old_ifs
  fi
fi

if [ -z "$chosen" ]; then
  path_py3=$(command -v python3 2>/dev/null || true)
  try_minimum "$path_py3"
fi

if [ -z "$chosen" ]; then
  fallback_path=$(command -v python3 2>/dev/null || true)
  fallback_ver=""
  if [ -n "$fallback_path" ]; then
    fallback_ver=$(probe_version "$fallback_path" || true)
  fi
  echo "✗ No local Python >= ${REQUIRED_MAJOR}.${REQUIRED_MINOR} found on self-hosted runner (PATH python3: ${fallback_path:-none} ${fallback_ver:-})." >&2
  echo "  Install Python ${REQUIRED_MAJOR}.${REQUIRED_MINOR} (e.g. 'brew install python@${REQUIRED_MAJOR}.${REQUIRED_MINOR}') or set STEVE_SELF_HOSTED_PYTHON." >&2
  exit 1
fi

chosen_dir=$(dirname "$chosen")
chosen_base=$(basename "$chosen")
if [ "$chosen_base" = "python3" ] && [ -f "$chosen_dir/../pyvenv.cfg" ]; then
  export_bin_dir="$chosen_dir"
else
  temp_root="${RUNNER_TEMP:-${TMPDIR:-/tmp}}"
  export_bin_dir="${temp_root%/}/self-hosted-python/bin"
  mkdir -p "$export_bin_dir"
  ln -sf "$chosen" "$export_bin_dir/python3"
  ln -sf "$chosen" "$export_bin_dir/python"
fi

if [ -n "${GITHUB_PATH:-}" ]; then
  printf '%s\n' "$export_bin_dir" >> "$GITHUB_PATH"
fi

if [ "$exact_match" -ne 1 ]; then
  echo "::warning::Exact Python ${REQUIRED_MAJOR}.${REQUIRED_MINOR} not found on self-hosted runner; using Python ${chosen_version} at ${chosen} (install python@${REQUIRED_MAJOR}.${REQUIRED_MINOR} for exact CI parity)."
fi

summary="self-hosted-python: python3 -> ${chosen} (Python ${chosen_version}, exact_3_13=${exact_match}, bin_dir=${export_bin_dir})"
echo "$summary"
if [ -n "${GITHUB_STEP_SUMMARY:-}" ]; then
  printf -- '- %s\n' "$summary" >> "$GITHUB_STEP_SUMMARY" || true
fi
