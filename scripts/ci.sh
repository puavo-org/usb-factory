#!/usr/bin/env bash
# SPDX-License-Identifier: GPL-2.0-or-later
# Copyright (c) Opinsys Oy 2025-2026

set -euo pipefail

CARGO="${CARGO:-cargo}"
CONTAINER="${CONTAINER:-container}"
IMAGE="${IMAGE:-usb-factory-linux-test:local}"

die() {
  printf '%s\n' "$1" >&2
  exit 1
}

require_command() {
  command -v "$1" >/dev/null 2>&1 || die "required command not found: $1"
}

run_in_container() {
  require_command "$CONTAINER"
  printf '==> %s build %s\n' "$CONTAINER" "$IMAGE"
  "$CONTAINER" build -t "$IMAGE" -f scripts/Containerfile.linux-test scripts
  mkdir -p target/container/registry
  printf '==> %s run %s scripts/ci.sh\n' "$CONTAINER" "$IMAGE"
  exec "$CONTAINER" run --rm \
    -v "$repo_root:/src" \
    -v "$repo_root/target/container/registry:/usr/local/cargo/registry" \
    -w /src \
    -e CARGO_TARGET_DIR=/src/target/container \
    "$IMAGE" ./scripts/ci.sh
}

require_command git
repo_root="$(git rev-parse --show-toplevel 2>/dev/null)" \
  || die "not inside a Git repository"
cd "$repo_root"

case "$(uname -s)" in
  Linux|Darwin|MINGW*|MSYS*) ;;
  *) die "unsupported host: $(uname -s)" ;;
esac

require_command "$CARGO"
awk 'length > 80 { print FILENAME ":" FNR ": line exceeds 80 columns"; bad=1 } END { exit bad }' README.md

printf '==> cargo fmt --check\n'
"$CARGO" fmt --all --check

printf '==> usb-factory selftest\n'
"$CARGO" run --features selftest -- selftest

printf '==> cargo clippy\n'
"$CARGO" clippy --all-targets --features selftest -- -D warnings
"$CARGO" clippy --all-targets -- -D warnings

printf '==> cargo build\n'
"$CARGO" build

printf 'local CI passed on %s\n' "$(uname -sm)"
if [[ $(uname -s) == Darwin ]]; then
  run_in_container
fi
