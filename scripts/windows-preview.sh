#!/usr/bin/env bash
# Portable Windows x64 build from Linux with MinGW-w64.
set -euo pipefail
cd "$(dirname "$0")/.."
source scripts/package-env.sh
export CARGO_TARGET_X86_64_PC_WINDOWS_GNU_LINKER=x86_64-w64-mingw32-gcc
target=x86_64-pc-windows-gnu
gst=$(realpath -e "${GSTREAMER_ROOT_MINGW_X86_64:-$PWD/target/cross-tools/gst/windows}")
export PKG_CONFIG_ALLOW_CROSS_x86_64_pc_windows_gnu=1
export PKG_CONFIG_LIBDIR_x86_64_pc_windows_gnu="$gst/lib/pkgconfig"
export PKG_CONFIG_PATH_x86_64_pc_windows_gnu=
cargo build --release --frozen --target "$target" -p talk-desktop --bin nextcloud-talk-native

mkdir -p target/packages
work=$(mktemp -d "$CARGO_TARGET_DIR/windows.XXXXXXXX")
trap 'rm -rf -- "$work"' EXIT
mkdir -p "$work/Talk/bin"
cp "$CARGO_TARGET_DIR/$target/release/nextcloud-talk-native.exe" "$work/Talk/bin/"
printf '@echo off\r\n"%%~dp0bin\\nextcloud-talk-native.exe"\r\n' >"$work/Talk/Talk.cmd"
cargo metadata --frozen --filter-platform "$target" --format-version 1 |
    python3 archlinux/notices.py "$work/Talk/licenses"
install -m644 LICENSE "$work/Talk/licenses/LICENSE"
python3 scripts/windows-media.py "$gst" "$work/Talk"
python3 scripts/check-package.py "$work/Talk/bin/nextcloud-talk-native.exe" "$work/Talk/licenses"
(cd "$work" && zip -qr Talk-Native-windows-x64.zip Talk && unzip -tq Talk-Native-windows-x64.zip)
mv "$work/Talk-Native-windows-x64.zip" target/packages/
