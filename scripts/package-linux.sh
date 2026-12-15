#!/usr/bin/env bash
# SPDX-License-Identifier: GPL-2.0-or-later
# Copyright (c) Opinsys Oy 2025-2026

set -euo pipefail

die() {
  printf '%s\n' "$1" >&2
  exit 1
}

[[ $# == 3 ]] || die "usage: $0 <linux-arm64|linux-x64> <source> <artifacts>"
platform=$1
source_dir=$2
artifacts=$3
case "$platform" in
  linux-arm64) arch=arm64 ;;
  linux-x64) arch=amd64 ;;
  *) die "unsupported platform: $platform" ;;
esac
[[ $source_dir == /* && -f $source_dir/Cargo.lock ]] ||
  die "expected an absolute source directory with Cargo.lock: $source_dir"
[[ $artifacts == /* && -d $artifacts ]] ||
  die "expected an absolute artifacts directory: $artifacts"

CONTAINER=${CONTAINER:-container}
command -v "$CONTAINER" >/dev/null ||
  die "required command not found: $CONTAINER"
image="usb-factory-package-$platform:local"
"$CONTAINER" build --platform "linux/$arch" -t "$image" \
  -f "$source_dir/scripts/Containerfile.package-linux" "$source_dir/scripts"

stage=$(mktemp -d "$artifacts/.usb-factory-$platform.XXXXXX")
trap 'rm -rf "$stage"' EXIT
"$CONTAINER" run --rm --platform "linux/$arch" --memory 4G \
  -u "$(id -u):$(id -g)" -v "$source_dir:/src:ro" -v "$stage:/out" \
  "$image" bash scripts/make-appimage.sh "$platform" "$(uname -sm)"
mv -f "$stage/usb-factory-$platform.AppImage" "$artifacts/"
