#!/usr/bin/env bash
# Sourced by build.sh. The SDK's NDK makefile generates the static plugin
# registry, Java helpers and a single, replaceable libgstreamer_android.so.
gst_root="${GSTREAMER_ROOT_ANDROID:-$PWD/target/cross-tools/gst/android}/${1-arm64}"
gst_root=$(realpath -e "$gst_root")
: "${abi:?}" "${triple:?}"
gst_dir="$CARGO_TARGET_DIR/android-media/$abi"
mkdir -p "$gst_dir"
gst_plugins=$(awk '!/^(alsa|pipewire|video4linux2) / {print $1}' \
    crates/talk-desktop/media-elements.txt | tr '\n' ' ')
gst_plugins+="opensles androidmedia videofilter volume"
for plugin in $gst_plugins; do
    [[ -s $gst_root/lib/gstreamer-1.0/libgst$plugin.a ]] || {
        echo "Missing required Android GStreamer plugin $plugin" >&2
        exit 1
    }
done
mk="$PWD/android/Android.mk"
(
    cd "$gst_dir" || exit
    "$ANDROID_NDK/ndk-build" NDK_PROJECT_PATH="$gst_dir" APP_BUILD_SCRIPT="$mk" \
        APP_ABI="$abi" APP_PLATFORM=android-28 APP_STL=c++_shared \
        GSTREAMER_ROOT="$gst_root" GSTREAMER_PLUGINS="$gst_plugins"
)
gst_lib="$gst_dir/libs/$abi"
test -s "$gst_lib/libgstreamer_android.so"
# Preserve the SDK's real version/dependency checks, replacing only the
# per-library link flags with the NDK's combined shared library.
pc="$gst_dir/pkgconfig"
mkdir -p "$pc"
for lib in glib-2.0 gobject-2.0 gmodule-no-export-2.0 gio-2.0 gstreamer-1.0 \
           gstreamer-{app,base,webrtc,sdp}-1.0; do
    sed -e "s|^prefix=.*|prefix=$gst_root|" \
        -e "s|^Libs:.*|Libs: -L$gst_lib -lgstreamer_android|" \
        -e '/^Libs.private:/d' "$gst_root/lib/pkgconfig/$lib.pc" > "$pc/$lib.pc"
done
export "PKG_CONFIG_ALLOW_CROSS_$triple=1"
export "PKG_CONFIG_LIBDIR_$triple=$pc:$gst_root/lib/pkgconfig"
export "PKG_CONFIG_PATH_$triple=$pc"
