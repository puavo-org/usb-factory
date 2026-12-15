#!/usr/bin/env bash
# SPDX-License-Identifier: GPL-2.0-or-later
# Copyright (c) Opinsys Oy 2025-2026

set -euo pipefail

CARGO=${CARGO:-cargo}

die() {
  printf '%s\n' "$1" >&2
  exit 1
}

for tool in git make awk sort tail cmp mktemp "$CARGO"; do
  command -v "$tool" >/dev/null || die "Missing command: $tool"
done
cd "$(git rev-parse --show-toplevel)"
number='(0|[1-9][0-9]*)'
semver="^${number}[.]${number}[.]${number}$"
[[ $# == 1 && $1 =~ $semver ]] || die 'Usage: scripts/release.sh X.Y.Z'
version=$1
git symbolic-ref -q HEAD >/dev/null || die 'Check out a branch before releasing.'
[[ $(git rev-parse --is-shallow-repository) == false ]] || die 'Fetch the full history first.'
status=$(git status --porcelain)
[[ -z $status ]] || die 'Commit or stash changes before releasing.'
[[ -z $(git tag --list "$version") ]] || die "Tag $version already exists."

package=$("$CARGO" pkgid --locked -p usb-factory)
current=${package##*[@#]}
[[ $current =~ $semver ]] || die "Invalid package version: $current"
previous=$(git tag --merged HEAD --sort=-v:refname |
  awk -v re="$semver" '$0 ~ re && !seen++')
head=$(git rev-parse HEAD)
range=$head
if [[ -n $previous ]]; then
  range="refs/tags/$previous..$head"
  latest=$(printf '%s\n' "$previous" "$current" "$version" | sort -V | tail -1)
  [[ $latest == "$version" && $version != "$previous" ]] ||
    die "Expected a newer version than $previous and no downgrade from $current."
else
  [[ $version == "$current" ]] || die "Use the existing version $current for the first release."
fi
notes=$(git log --first-parent --no-merges --format='- %s (%an)' "$range" --)
[[ -n $notes ]] || die 'No changes to release.'

if [[ $version != "$current" ]]; then
  work=$(mktemp -d "$(git rev-parse --git-path release.XXXXXXXX)")
  cleanup() {
    if [[ -s $work/bump.patch ]]; then
      git apply -R "$work/bump.patch" || printf 'Check Cargo.toml and Cargo.lock.\n' >&2
    fi
    rm -rf "$work"
  }
  trap cleanup EXIT
  awk -v version="$version" '
    /^\[/ { package = ($0 == "[package]") }
    package && /^version = / { $0 = "version = \"" version "\""; changed++ }
    { print }
    END { if (changed != 1) exit 1 }
  ' Cargo.toml > "$work/Cargo.toml"
  mv "$work/Cargo.toml" Cargo.toml
  git diff -- Cargo.toml > "$work/bump.patch"
  "$CARGO" tree --depth 0 >/dev/null
  git diff -- Cargo.toml Cargo.lock > "$work/bump.patch"
fi
make ci CARGO="$CARGO"
[[ $(git rev-parse HEAD) == "$head" ]] || die 'HEAD changed during validation.'
package=$("$CARGO" pkgid --locked -p usb-factory)
[[ ${package##*[@#]} == "$version" ]] || die 'Cargo version mismatch.'
if [[ $version != "$current" ]]; then
  git diff -- Cargo.toml Cargo.lock | cmp -s - "$work/bump.patch" ||
    die 'Cargo files changed during validation.'
  git commit -s -m "usb-factory: bump the version to $version" -- Cargo.toml Cargo.lock
  trap - EXIT
  rm -rf "$work"
fi
status=$(git status --porcelain)
[[ -z $status ]] || die 'Working tree changed during release preparation.'
git tag -s "$version" -m "usb-factory $version" -m "$notes"
printf 'Push the commit and signed tag %s to GitHub, then run:\n' "$version"
printf '  make package\n  make publish GH_REPO=OWNER/REPO\n'
