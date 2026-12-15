#!/usr/bin/env bash
# SPDX-License-Identifier: GPL-2.0-or-later
# Copyright (c) Opinsys Oy 2025-2026
# Run inside the target container from the read-only source archive.

set -euo pipefail
umask 022

platform=$1
host=$2
case "$platform:$(dpkg --print-architecture)" in
  linux-arm64:arm64)
    arch=aarch64
    runtime_sha=00cbdfcf917cc6c0ff6d3347d59e0ca1f7f45a6df1a428a0d6d8a78664d87444
    ;;
  linux-x64:amd64)
    arch=x86_64
    runtime_sha=2fca8b443c92510f1483a883f60061ad09b46b978b2631c807cd873a47ec260d
    ;;
  *) echo "wrong container architecture for $platform" >&2; exit 1 ;;
esac

work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT
url=https://github.com/AppImage/type2-runtime/releases/download/20251108
curl -fsSL --retry 3 "$url/runtime-$arch" -o "$work/runtime"
printf '%s  %s\n' "$runtime_sha" "$work/runtime" | sha256sum -c -

# Keep libssl even when only libcrypto symbols are referenced.
OPENSSL_STATIC=0 cargo rustc --locked --release --bin usb-factory \
  --target-dir "$work/target" -- \
  -C link-arg=-Wl,--push-state,--no-as-needed,-lssl,-lcrypto,--pop-state \
  -C link-arg=-Wl,-rpath,\$ORIGIN/../lib

app=$work/AppDir
bin=$app/usr/bin/usb-factory
licenses=$app/usr/share/licenses/usb-factory
mkdir -p "$app/usr/bin" "$app/usr/lib" "$licenses"
install -m 755 "$work/target/release/usb-factory" "$bin"
ln -s usr/bin/usb-factory "$app/AppRun"
needed=$(readelf -d "$bin" | awk '/\(NEEDED\)/ {print $NF}')
for lib in libcrypto.so.3 libssl.so.3 libudev.so.1 libgcc_s.so.1; do
  if ! grep -Fxq "[$lib]" <<<"$needed"; then
    echo "missing DT_NEEDED: $lib" >&2
    exit 1
  fi
  path=$(gcc -print-file-name="$lib")
  install -m 644 "$path" "$app/usr/lib/$lib"
done

cp LICENSE LICENSE-APACHE LICENSE-MIT "$licenses/"
for package in libssl3 libudev1 libgcc-s1; do
  cp "/usr/share/doc/$package/copyright" "$licenses/$package.copyright"
done
cp /usr/share/common-licenses/{LGPL-2.1,GPL-3} "$licenses/"
cat >"$licenses/AppImage-runtime.LICENSE" <<'EOF'
MIT License

Copyright (c) 2004-23 probonopd

Permission is hereby granted, free of charge, to any person obtaining a copy
of this software and associated documentation files (the "Software"), to deal
in the Software without restriction, including without limitation the rights
to use, copy, modify, merge, publish, distribute, sublicense, and/or sell
copies of the Software, and to permit persons to whom the Software is
furnished to do so, subject to the following conditions:

The above copyright notice and this permission notice shall be included in all
copies or substantial portions of the Software.

THE SOFTWARE IS PROVIDED "AS IS", WITHOUT WARRANTY OF ANY KIND, EXPRESS OR
IMPLIED, INCLUDING BUT NOT LIMITED TO THE WARRANTIES OF MERCHANTABILITY,
FITNESS FOR A PARTICULAR PURPOSE AND NONINFRINGEMENT. IN NO EVENT SHALL THE
AUTHORS OR COPYRIGHT HOLDERS BE LIABLE FOR ANY CLAIM, DAMAGES OR OTHER
LIABILITY, WHETHER IN AN ACTION OF CONTRACT, TORT OR OTHERWISE, ARISING FROM,
OUT OF OR IN CONNECTION WITH THE SOFTWARE OR THE USE OR OTHER DEALINGS IN THE
SOFTWARE.

The AppImage runtime executable contains statically linked code from
the following third party libraries, which are licensed under
the following terms:

* musl libc, licensed under the terms of
  https://git.musl-libc.org/cgit/musl/tree/COPYRIGHT
* libfuse, licensed under the terms of
  https://github.com/libfuse/libfuse/blob/master/LGPL2.txt
* squashfuse, licensed under the terms of
  https://github.com/vasi/squashfuse/blob/master/LICENSE
* libzstd, licensed under the terms of
  https://github.com/facebook/zstd/blob/dev/LICENSE
* zlib, licensed under the terms of
  https://zlib.net/zlib_license.html
EOF

cat >"$app/usb-factory.desktop" <<'EOF'
[Desktop Entry]
Type=Application
Name=usb-factory
Exec=usb-factory
Icon=usb-factory
Categories=System;
Terminal=true
EOF
cat >"$app/usb-factory.svg" <<'EOF'
<svg xmlns="http://www.w3.org/2000/svg" width="32" height="32">
  <path fill="#888" d="M10 1h12v10H10z"/>
  <rect x="6" y="10" width="20" height="21" rx="3" fill="#245"/>
</svg>
EOF
ln -s usb-factory.svg "$app/.DirIcon"

image=$work/usb-factory-$platform.AppImage
mksquashfs "$app" "$work/root.squashfs" -noappend -all-root -no-progress
cat "$work/runtime" "$work/root.squashfs" >"$image"
chmod 755 "$image"

if [[ $host == 'Darwin arm64' && $arch == x86_64 ]]; then
  # Rosetta cannot execute the static PIE runtime. Extract its payload directly.
  unsquashfs -no-progress -offset "$(stat -c %s "$work/runtime")" \
    -d "$work/extracted" "$image"
  version=$("$work/extracted/AppRun" --version)
else
  version=$(APPIMAGE_EXTRACT_AND_RUN=1 "$image" --version)
fi
if [[ $version != 'usb-factory '* ]]; then
  echo "bad version: $version" >&2
  exit 1
fi
printf '%s\n' "$version"
install -m 755 "$image" /out/
