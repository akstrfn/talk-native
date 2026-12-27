#!/usr/bin/env bash
# Fetch separately from offline builds. With --verify, require the cached bytes.
set -euo pipefail
cd "$(dirname "$0")/.."
dest=target/release-deps
mkdir -p "$dest"
verify=false
if [[ ${1:-} == --verify ]]; then
    verify=true
    shift
fi

asset() {
    local file="$dest/$1" hash=$2 url=$3 attempt
    if ! $verify && [[ ! -f $file ]]; then
        # A partial SDK can be hundreds of MiB. Resume interrupted transfers
        # but never use partial or unchecked content as a build input.
        for attempt in 1 2 3 4; do
            if curl --fail --location --show-error --silent --proto '=https' --http1.1 \
                --connect-timeout 30 --speed-limit 1024 --speed-time 90 \
                --continue-at - -o "$file.part" "$url"; then
                break
            fi
            if (( attempt == 4 )); then return 1; fi
            sleep "$((attempt * 2))"
        done
        echo "$hash  $file.part" | sha256sum --check
        mv "$file.part" "$file"
    fi
    echo "$hash  $file" | sha256sum --check
}

case "${1:-}" in
    appimage)
        asset appimagetool ed4ce84f0d9caff66f50bcca6ff6f35aae54ce8135408b3fa33abfc3cb384eb0 \
            https://github.com/AppImage/appimagetool/releases/download/1.9.1/appimagetool-x86_64.AppImage
        asset runtime-x86_64 2fca8b443c92510f1483a883f60061ad09b46b978b2631c807cd873a47ec260d \
            https://github.com/AppImage/type2-runtime/releases/download/20251108/runtime-x86_64
        asset appimage-source.tar.gz 4c4f6df4647c9f01f871d7edd3716d8aeeffda9d22ffbebe3fccd95a6ab52c95 \
            https://codeload.github.com/AppImage/type2-runtime/tar.gz/refs/tags/20251108
        asset fuse-3.15.0.tar.xz 70589cfd5e1cff7ccd6ac91c86c01be340b227285c5e200baa284e401eea2ca0 \
            https://github.com/libfuse/libfuse/releases/download/fuse-3.15.0/fuse-3.15.0.tar.xz
        asset squashfuse-0.5.2.tar.gz db0238c5981dabbd80ee09ae15387f390091668ca060a7bc38047912491443d3 \
            https://github.com/vasi/squashfuse/archive/0.5.2.tar.gz
        asset musl-1.2.5.tar.gz a9a118bbe84d8764da0ea0d28b3ab3fae8477fc7e4085d90102b8596fc7c75e4 \
            https://deb.debian.org/debian/pool/main/m/musl/musl_1.2.5.orig.tar.gz
        asset libzstd.txt 7055266497633c9025b777c78eb7235af13922117480ed5c674677adc381c9d8 \
            https://raw.githubusercontent.com/facebook/zstd/v1.5.6/LICENSE
        asset zlib.txt 845efc77857d485d91fb3e0b884aaa929368c717ae8186b66fe1ed2495753243 \
            https://raw.githubusercontent.com/madler/zlib/v1.3.1/LICENSE
        asset mimalloc.txt 19c99805e7a44a34b297a75d1edea9985e300066dfc024d5c99d4236d4573b5d \
            https://raw.githubusercontent.com/microsoft/mimalloc/v2.1.7/LICENSE
        ;;
    media-source)
        asset cerbero-1.28.10.tar.xz a8a2ff9dd7bd58adcbb4dc5318d5127e883e711132bdeb6f634af9192a8943e9 \
            https://gstreamer.freedesktop.org/data/pkg/src/1.28.10/cerbero-1.28.10.tar.xz
        # The upstream source mirror contains the dependency tarballs. Its
        # companion Git tag also provides the build recipes and patches.
        asset cerbero-recipes-1.28.10.tar.gz 08a54b6c706df5c6f5fcae3f987b7f2d3a39f5ba4afb3bf6bcdf920db897021f \
            https://gitlab.freedesktop.org/gstreamer/cerbero/-/archive/1.28.10/cerbero-1.28.10.tar.gz
        ;;
    windows)
        asset gstreamer-mingw.exe 3f1babce27fb9d798c515da8cb23325c98283cfded38ca09f9b66a02ab0b2c80 \
            https://gstreamer.freedesktop.org/data/pkg/windows/1.28.10/mingw/gstreamer-1.0-mingw-x86_64-1.28.10.exe
        ;;
    *) echo "Usage: bash scripts/release-deps.sh [--verify] appimage|media-source|windows" >&2; exit 2 ;;
esac
