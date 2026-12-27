#!/usr/bin/env bash
# Shared NDK, Skia and GStreamer setup for offline builds and tests.
source scripts/package-env.sh
export ANDROID_HOME="${ANDROID_HOME:?Set ANDROID_HOME to the Android SDK}"
export ANDROID_NDK="${ANDROID_NDK:-$ANDROID_HOME/ndk/30.0.16248370}"
export ANDROID_PLATFORM=36 ANDROID_BUILD_TOOLS_VERSION=36.0.0
llvm="$ANDROID_NDK/toolchains/llvm/prebuilt/linux-x86_64/bin"
case "${1-arm64}" in
    arm64)
        abi=arm64-v8a
        target=aarch64-linux-android
        checksum=0f0b2b3d89dc92fdeef0aa052120fe7d8a24aba429b9398d85448c2952a700e2
        ;;
    x86_64)
        abi=x86_64
        target=x86_64-linux-android
        checksum=e8a67f758d80871117c5a85f3bb3d19f5361e6ed17a65b8888acc0151654c322
        ;;
    *) echo "Usage: bash android/build.sh [arm64|x86_64]" >&2; exit 2 ;;
esac
triple=${target//-/_}
export PATH="$llvm:$PATH"
export "CC_$triple=${target}28-clang"
export "CXX_$triple=${target}28-clang++"
# Vendored OpenSSL records CC and its module directories in the library.
# Android uses a static build without loadable modules. Use its runtime
# configuration directory for these labels instead of Cargo's install path.
flags="CFLAGS_$triple"
export "$flags=${!flags:-} -UENGINESDIR -DENGINESDIR=OPENSSLDIR -UMODULESDIR -DMODULESDIR=OPENSSLDIR"
export "AR_$triple=$llvm/llvm-ar"
export "CARGO_TARGET_${triple^^}_LINKER=$llvm/${target}28-clang"

skia="target/skia-binaries-30669978c3f39a73e8a7-$target-ganesh-gl-jpegd-jpege-pdf-vulkan.tar.gz"
echo "$checksum  $skia" | sha256sum -c -
export SKIA_BINARIES_URL="file://$PWD/target/skia-binaries-{key}.tar.gz"
source android/media.sh
