#!/usr/bin/env bash
# Android packages from Linux. Only local previews use the development key.
set -euo pipefail
umask 077
cd "$(dirname "$0")/.."
source android/environment.sh
tools="$ANDROID_HOME/build-tools/$ANDROID_BUILD_TOOLS_VERSION"
apk="Talk-android-${1-arm64}.apk"
out=target/packages
rust_args=()
link_args=()
manifest=android/AndroidManifest.xml
if [[ $# == 2 && ${2-} == --media-tests ]]; then
    out=target/android-tests
    apk="Talk-media-tests-$abi.apk"
    export TALK_CLIPS
    TALK_CLIPS="$(realpath -e "${TALK_CLIPS:?Set TALK_CLIPS to the synthetic clips directory}")"
    rust_args=(--cfg talk_media_test)
elif [[ $# == 2 && ${2-} == --unsigned-release ]]; then
    version=${TALK_VERSION:?Set TALK_VERSION to the release version without the v prefix}
    code=${TALK_ANDROID_VERSION_CODE:?Set an increasing Android version code}
    [[ $version =~ ^[0-9]+\.[0-9]+\.[0-9]+(-[a-zA-Z0-9.-]+)?$ &&
       $code =~ ^[1-9][0-9]{0,9}$ && $code -le 2100000000 ]] || {
        echo "Invalid Android version or version code" >&2
        exit 2
    }
    out=target/android-unsigned
    apk="Talk-Native-$version-android-$1-unsigned.apk"
    link_args=(--rename-manifest-package io.github.akstrfn.talknative
        --replace-version --version-name "$version" --version-code "$code")
elif [[ $# -gt 1 ]]; then
    echo "Usage: bash android/build.sh [arm64|x86_64] [--media-tests|--unsigned-release]" >&2
    exit 2
fi
# Older NDKs can leave unresolved Skia symbols in an otherwise valid APK.
cargo rustc --release --frozen --target "$target" -p talk-desktop --lib --crate-type cdylib \
    -- "${rust_args[@]}" -C link-arg=-Wl,--no-undefined

mkdir -p "$out"
work=$(mktemp -d "$CARGO_TARGET_DIR/android.XXXXXXXX")
trap 'rm -rf -- "$work"' EXIT
mkdir -p "$work/lib/$abi" "$work/res/drawable-nodpi"
lib="$CARGO_TARGET_DIR/$target/release/libtalk_desktop.so"
cp "$lib" "$gst_lib/libgstreamer_android.so" "$gst_lib/libc++_shared.so" "$work/lib/$abi/"
"$llvm/llvm-strip" --strip-unneeded "$work/lib/$abi/libc++_shared.so"
python3 android/check-libs.py "$llvm" "$work/lib/$abi" "$target"
licenses="$work/assets/licenses"
cargo metadata --frozen --filter-platform "$target" --format-version 1 |
    python3 archlinux/notices.py "$licenses"
tar -xOf "$skia" skia-binaries/LICENSE_SKIA >"$licenses/LICENSE_SKIA"
cp "$ANDROID_NDK"/NOTICE{,.toolchain} "$licenses/"
cp -R "$gst_root/share/licenses" "$licenses/gstreamer"
cp "$gst_root/share/versions.txt" "$licenses/gstreamer/"
python3 scripts/check-package.py "$lib" "$licenses"
rsvg-convert -w 192 -h 192 resources/nextcloud-talk-slint.svg -o "$work/res/drawable-nodpi/talk.png"
"$tools/aapt2" compile --dir "$work/res" -o "$work/resources.zip"
if [[ ${2-} == --media-tests ]]; then
    sed -e 's/package="app.talknative.preview"/package="app.talknative.mediatests"/' \
        -e 's/android:name="\./android:name="app.talknative.preview./' \
        -e 's/android:label="Talk Native"/android:label="Talk Media Tests"/' \
        -e '/android.permission.\(RECORD_AUDIO\|CAMERA\)/d' \
        "$manifest" >"$work/AndroidManifest.xml"
    manifest="$work/AndroidManifest.xml"
fi
"$tools/aapt2" link -I "$ANDROID_HOME/platforms/android-$ANDROID_PLATFORM/android.jar" \
    --manifest "$manifest" "${link_args[@]}" -A "$work/assets" -o "$work/base.apk" "$work/resources.zip"
platform="$ANDROID_HOME/platforms/android-$ANDROID_PLATFORM/android.jar"
mkdir "$work/classes"
mapfile -t gst_sources < <(find "$gst_dir/src" -name '*.java' -print)
javac --release 11 -classpath "$platform" -d "$work/classes" android/*.java "${gst_sources[@]}"
mapfile -t classes < <(find "$work/classes" -name '*.class' -print)
"$tools/d8" --min-api 28 --lib "$platform" --output "$work" "${classes[@]}"
(cd "$work" && zip -q base.apk classes.dex "lib/$abi/"*.so)
"$tools/zipalign" -P 16 4 "$work/base.apk" "$work/aligned.apk"

if [[ ${2-} == --unsigned-release ]]; then
    "$tools/zipalign" -c -P 16 4 "$work/aligned.apk"
    "$tools/aapt2" dump badging "$work/aligned.apk" >"$work/badging"
    grep -F "package: name='io.github.akstrfn.talknative' versionCode='$code' versionName='$version'" "$work/badging"
    grep -F "launchable-activity: name='app.talknative.preview.TalkActivity'" "$work/badging"
    mv "$work/aligned.apk" "$out/$apk"
    echo "Unsigned APK for offline signing only: $out/$apk"
    exit 0
fi

# A local test identity allows in-place updates until the preview key is removed.
mkdir -p target/android-preview
key=target/android-preview/preview.p12
if [[ ! -e $key ]]; then
    keytool -genkeypair -keystore "$key" -storetype PKCS12 -storepass android \
        -alias preview -dname "CN=Talk Local Preview" -keyalg RSA -keysize 3072 -validity 3650
fi
"$tools/apksigner" sign --ks "$key" --ks-pass pass:android --v4-signing-enabled false \
    --out "$work/$apk" "$work/aligned.apk"
"$tools/apksigner" verify --verbose "$work/$apk"
"$tools/zipalign" -c -P 16 4 "$work/$apk"
mv "$work/$apk" "$out/"
