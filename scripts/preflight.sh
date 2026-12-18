#!/usr/bin/env bash
# Push preflight: the lint and test commands of .github/workflows/ci.yml, run
# locally. Keep this file and ci.yml in step: change one, change the other.
# The toolchain comes from rust-toolchain.toml, same as CI. Never add +stable.
# Copyright (c) 2026 okooo5km(十里)
#
# Usage: scripts/preflight.sh
set -euo pipefail
cd "$(dirname "$0")/.."

# core.hooksPath is local git config, so a fresh clone starts without the gate.
if [[ "$(git config --get core.hooksPath || true)" != ".githooks" ]]; then
  git config core.hooksPath .githooks
  echo "==> enabled .githooks pre-push gate"
fi

# The checks below read the working tree, CI reads the commit.
dirty="$(git status --porcelain -- '*.rs' '*.toml' '*.lock' '*.c' '*.h' '*.cpp')"
if [[ -n "$dirty" ]]; then
  echo "preflight: uncommitted source changes, commit them first:" >&2
  echo "$dirty" >&2
  exit 1
fi

echo "==> $(rustc --version)"
set -x
cargo fmt --all -- --check
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace
{ set +x; } 2>/dev/null
echo "==> preflight OK"
