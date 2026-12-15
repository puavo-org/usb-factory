#!/usr/bin/env bash
# SPDX-License-Identifier: GPL-2.0-or-later
# Copyright (c) Opinsys Oy 2025-2026

set -euo pipefail

GH=${GH:-gh}
GH_REPO=${GH_REPO:-puavo-org/usb-factory}
export GH_HOST=github.com
CARGO=${CARGO:-cargo}

die() {
  printf '%s\n' "$1" >&2
  exit 1
}

for tool in git shasum cmp mktemp jq "$GH" "$CARGO"; do
  command -v "$tool" >/dev/null || die "Missing command: $tool"
done
[[ ${GH_REPO:-} =~ ^[a-zA-Z0-9_-]+/[a-zA-Z0-9_.-]+$ ]] || die 'Set GH_REPO=OWNER/REPO.'
cd "$(git rev-parse --show-toplevel)"
status=$(git status --porcelain)
[[ -z $status ]] || die 'Publish from a clean checkout.'
package=$("$CARGO" pkgid --locked -p usb-factory)
version=${1:-${package##*[@#]}}
[[ $version =~ ^[0-9]+\.[0-9]+\.[0-9]+$ && $version == "${package##*[@#]}" ]] ||
  die "Expected version ${package##*[@#]} from Cargo.toml."
ref=refs/tags/$version
git verify-tag "$ref"
tag=$(git rev-parse "$ref")
commit=$(git rev-parse "$ref^{commit}")
[[ $commit == "$(git rev-parse HEAD)" ]] || die "Check out tag $version first."

[[ -d target/artifacts ]] || die 'Run make package first.'
work=$(mktemp -d "$PWD/target/publish.XXXXXXXX")
trap 'rm -rf "$work"' EXIT
artifacts=(
  usb-factory-darwin-arm64.tar.gz
  usb-factory-linux-arm64.AppImage
  usb-factory-linux-x64.AppImage
  usb-factory-win32-x64.zip
)
assets=()
for file in "${artifacts[@]}"; do
  for name in "$file" "$file.sha256" "$file.commit"; do
    src=target/artifacts/$name
    [[ -s $src && -f $src && ! -L $src ]] || die "Missing or invalid $src; run make package."
    cp "$src" "$work/"
    assets+=("$name")
  done
  printf '%s\n' "$commit" | cmp -s - "$work/$file.commit" || die "Wrong commit: $file"
  (cd "$work" && shasum -a 256 "$file" | cmp -s - "$file.sha256") || die "Wrong checksum: $file"
done
(cd "$work" && shasum -a 256 "${assets[@]}") | jq -Rn '
  [inputs | split("  ") | {key: .[1], value: ("sha256:" + .[0])}] | from_entries
' > "$work/expected.json"

check_tag() {
  local remote
  remote=$("$GH" api "repos/$GH_REPO/git/ref/tags/$version" --jq .object.sha)
  [[ $remote == "$tag" ]] || die "GitHub tag $version differs from the signed local tag."
}

release_id() {
  "$GH" release view "$version" --repo "$GH_REPO" --json databaseId --jq .databaseId
}

check_draft() {
  "$GH" api "repos/$GH_REPO/releases/$id" | jq -er \
    --arg version "$version" --slurpfile expected "$work/expected.json" '
    if .tag_name != $version or .draft != true or .prerelease != false then
      error("expected a draft for " + $version)
    elif any(.assets[]; .state != "uploaded" or .digest == null or
                        .digest != $expected[0][.name]) then
      error("unexpected, incomplete or mismatched release asset")
    else ($expected[0] | keys) - [.assets[].name] end
  ' > "$work/missing.json"
}

check_tag
if ! id=$(release_id 2> "$work/error"); then
  [[ $(<"$work/error") == 'release not found' ]] || die "$(<"$work/error")"
  git for-each-ref --format='%(contents:subject)%0a%0a%(contents:body)' \
    "$ref" > "$work/notes"
  "$GH" release create "$version" --repo "$GH_REPO" --verify-tag --draft \
    --notes-file "$work/notes" --title "usb-factory $version"
  id=$(release_id)
fi
[[ $id =~ ^[0-9]+$ ]] || die 'Invalid GitHub release ID.'
check_draft
missing=$(jq -r '.[]' "$work/missing.json")
if [[ -n $missing ]]; then
  upload=()
  while IFS= read -r name; do upload+=("$work/$name"); done <<< "$missing"
  "$GH" release upload "$version" --repo "$GH_REPO" "${upload[@]}"
  check_draft
  jq -e 'length == 0' "$work/missing.json" >/dev/null || die 'Incomplete draft; rerun make publish.'
fi
check_tag
"$GH" api --method PATCH "repos/$GH_REPO/releases/$id" -F draft=false --jq .html_url
