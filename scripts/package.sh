#!/usr/bin/env bash
# SPDX-License-Identifier: GPL-2.0-or-later
# Copyright (c) Opinsys Oy 2025-2026

set -euo pipefail

CARGO=${CARGO:-cargo}
export CONTAINER=${CONTAINER:-container}

require() {
  command -v "$1" >/dev/null || { echo "Missing command: $1" >&2; exit 1; }
}

for tool in git tar shasum; do require "$tool"; done
cd "$(git rev-parse --show-toplevel)"
case $(uname -s) in
  Darwin) defaults='darwin-arm64 linux-arm64 linux-x64 win32-x64' ;;
  Linux) defaults='linux-arm64 linux-x64 win32-x64' ;;
  *) echo 'Packaging requires macOS or Linux.' >&2; exit 1 ;;
esac
read -r -a platforms <<< "${PLATFORMS:-$defaults}"
for platform in "${platforms[@]}"; do
  case $platform in
    darwin-arm64)
      [[ $(uname -sm) == 'Darwin arm64' ]] || { echo 'Requires Apple Silicon.' >&2; exit 1; }
      for tool in "$CARGO" install_name_tool otool codesign; do require "$tool"; done
      if [[ -z ${OPENSSL_DIR:-} ]]; then
        require brew
        OPENSSL_DIR=$(brew --prefix openssl@3)
      fi ;;
    linux-arm64|linux-x64|win32-x64) require "$CONTAINER" ;;
    *) echo "Unknown platform: $platform" >&2; exit 1 ;;
  esac
done

commit=$(git rev-parse HEAD)
status=$(git status --porcelain --untracked-files=normal)
if [[ -n $status ]]; then
  echo 'Commit changes before packaging: packages are built from HEAD.' >&2
  exit 1
fi
mkdir -p target/artifacts
work=$(mktemp -d "$PWD/target/package.XXXXXXXX")
trap 'rm -rf "$work"' EXIT
src=$work/source
out=$work/artifacts
mkdir "$src" "$out"
git archive "$commit" | tar -xf - -C "$src"

package_mac() {
  local bundle=$work/usb-factory binary lib dep deps
  mkdir "$bundle"
  (cd "$src" && OPENSSL_STATIC=0 OPENSSL_DIR="$OPENSSL_DIR" \
    "$CARGO" build --locked --release --target-dir "$work/mac")
  cp "$work/mac/release/usb-factory" "$bundle/"
  cp "$src"/LICENSE* "$src/README.md" "$src"/varlink/*.varlink "$bundle/"
  cp "$OPENSSL_DIR/LICENSE.txt" "$bundle/LICENSE-OpenSSL.txt"
  for lib in libcrypto.3.dylib libssl.3.dylib; do
    cp "$OPENSSL_DIR/lib/$lib" "$bundle/"
    chmod u+w "$bundle/$lib"
    install_name_tool -id "@loader_path/$lib" "$bundle/$lib"
  done
  for binary in "$bundle/libcrypto.3.dylib" "$bundle/libssl.3.dylib" "$bundle/usb-factory"; do
    deps=$(otool -L "$binary" | awk '$1 ~ /^\/.*\/lib(crypto|ssl)\.3\.dylib$/ {print $1}')
    while IFS= read -r dep; do
      [[ -n $dep ]] || continue
      install_name_tool -change "$dep" "@loader_path/${dep##*/}" "$binary"
    done <<< "$deps"
    codesign --force --sign - "$binary"
    codesign --verify "$binary"
  done
  for lib in libcrypto.3.dylib libssl.3.dylib; do
    otool -L "$bundle/usb-factory" | grep -F "@loader_path/$lib"
  done
  "$bundle/usb-factory" --version
  COPYFILE_DISABLE=1 tar -czf "$out/$artifact" -C "$work" usb-factory
}

for platform in "${platforms[@]}"; do
  echo "==> $platform ($commit)"
  artifact=usb-factory-$platform
  case $platform in
    darwin-arm64)
      artifact+=.tar.gz
      package_mac ;;
    linux-*)
      artifact+=.AppImage
      "$src/scripts/package-linux.sh" "$platform" "$src" "$out" ;;
    win32-x64)
      artifact+=.zip
      "$src/scripts/package-windows.sh" "$src" "$out" ;;
  esac
  (
    cd "$out"
    test -s "$artifact"
    shasum -a 256 "$artifact" > "$artifact.sha256"
    printf '%s\n' "$commit" > "$artifact.commit"
    shasum -a 256 -c "$artifact.sha256"
    test "$(<"$artifact.commit")" = "$(git -C "$OLDPWD" rev-parse HEAD)"
  )
done
mv "$out"/* target/artifacts/
