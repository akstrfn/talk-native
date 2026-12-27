#!/usr/bin/env bash
# Linux x86-64, system GStreamer and audio services. Keep the system's plugin
# registry, driver ABI, security updates and codec licensing under its control.
set -euo pipefail
cd "$(dirname "$0")/.."
[[ $(uname -sm) == 'Linux x86_64' ]] || { echo "Expected Linux x86-64" >&2; exit 2; }
source scripts/package-env.sh
bash scripts/release-deps.sh --verify appimage
deps=$PWD/target/release-deps
chmod +x "$deps/appimagetool"
cargo build --frozen --release -p talk-desktop --bin nextcloud-talk-native

work=$(mktemp -d "$CARGO_TARGET_DIR/appimage.XXXXXXXX")
trap 'rm -rf -- "$work"' EXIT
app=$work/Talk.AppDir
out=$PWD/target/packages
exe=nextcloud-talk-native
id=nextcloud-talk-slint
licenses=$app/usr/share/licenses/talk-native
mkdir -p "$app/usr/bin" "$app/usr/share/applications" \
    "$app/usr/share/icons/hicolor/scalable/apps" "$licenses" "$out"
install -m755 "$CARGO_TARGET_DIR/release/$exe" "$app/usr/bin/$exe"
install -m644 "resources/$id.desktop" "$app/usr/share/applications/"
install -m644 "resources/$id.svg" "$app/usr/share/icons/hicolor/scalable/apps/"
ln -s "usr/bin/$exe" "$app/AppRun"
ln -s "usr/share/applications/$id.desktop" "$app/$id.desktop"
ln -s "usr/share/icons/hicolor/scalable/apps/$id.svg" "$app/$id.svg"
ln -s "$id.svg" "$app/.DirIcon"
cargo metadata --frozen --filter-platform "$(rustc --print host-tuple)" --format-version 1 |
    python3 archlinux/notices.py "$licenses"
install -m644 LICENSE "$licenses/LICENSE"
tar -xOf "$deps/appimage-source.tar.gz" type2-runtime-20251108/LICENSE >"$licenses/AppImage.txt"
tar -xOf "$deps/fuse-3.15.0.tar.xz" fuse-3.15.0/LGPL2.txt >"$licenses/libfuse.txt"
tar -xOf "$deps/squashfuse-0.5.2.tar.gz" squashfuse-0.5.2/LICENSE >"$licenses/squashfuse.txt"
tar -xOf "$deps/musl-1.2.5.tar.gz" musl-1.2.5/COPYRIGHT >"$licenses/musl.txt"
cp "$deps"/{libzstd,zlib,mimalloc}.txt "$licenses/"
python3 scripts/check-package.py "$app/usr/bin/$exe" "$licenses"
image=Talk-Native-x86_64.AppImage
bash scripts/offscreen-test.sh env ARCH=x86_64 "$deps/appimagetool" --appimage-extract-and-run \
    --runtime-file "$deps/runtime-x86_64" "$app" "$work/$image"
# Use the finished image. Headless checks also work on builders without FUSE.
bash scripts/offscreen-test.sh "$work/$image" --appimage-extract-and-run --help 2>&1 |
    grep -F 'Usage: nextcloud-talk-native'
tar -cf "$work/runtime-sources.tar" -C "$deps" appimage-source.tar.gz fuse-3.15.0.tar.xz \
    squashfuse-0.5.2.tar.gz musl-1.2.5.tar.gz
mv "$work/runtime-sources.tar" "$out/Talk-Native-AppImage-sources.tar"
mv "$work/$image" "$out/$image"
