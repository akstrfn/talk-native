# Release checklist

Use a clean checkout of the exact revision being released. Run the
[build and test checks](build.md) and [isolated package tests](../scripts/cross/README.md)
for each platform being offered. Record the revision, toolchain versions,
platforms tested and remaining limitations in the release notes. Omit a
platform if its checks are incomplete.

## Desktop packages

The [desktop workflow](../.github/workflows/release.yml) runs manually or
on a `v*` tag. It runs the normal CI suite, builds on Debian 13, starts the
AppImage in extraction mode and checks the unpacked Windows executable on a
Windows runner. It has read access to repository contents and leaves a
`desktop-candidates` artifact for seven days. Publication is manual.

1. For a rehearsal, run **Desktop release candidates** from Actions.
   For a release, tag the reviewed commit and use the successful **tag run**.
2. Extract its artifact into an empty directory. Run `sha256sum -c SHA256SUMS`
   there. Restore the AppImage's executable bit after downloading it.
3. From the repository root, run `bash scripts/release-deps.sh media-source`.
   Copy `cerbero-1.28.10.tar.xz` and `cerbero-recipes-1.28.10.tar.gz` from
   `target/release-deps/` into that directory. Keep both verified archives
   alongside the Windows ZIP or any Android APK.
4. Test the files you intend to publish on their target systems. Confirm
   browser sign-in, tray and startup where supported, a file transfer,
   microphone and camera permissions, screen sharing and logout. Use a
   disposable test account. State clearly which binaries are unsigned.
5. Include the AppImage, `Talk-Native-AppImage-sources.tar`, Windows ZIP
   and both media archives for a two-platform release. Add only tested,
   signed Android packages. Regenerate `SHA256SUMS` over the final files
   after signing. Compare the draft's attachments and checksums with those
   files. Keep logs, test builds and signing material out of the release.
6. After publication, update the [README](../README.md) preview version,
   download buttons and release notes link. Check each link while signed out.

Link to [platform requirements](install.md) and list minimum versions, known
limitations and the source archives in the release description. Users on
Arch can build the selected Git revision with [makepkg](../archlinux/PKGBUILD).

### Local AppImage build

On x86-64 Linux, install the [build dependencies](build.md), `curl`, `file`,
`xz` and `desktop-file-utils`. Use Debian 13 for the published build.
The AppImage dynamically links to the build distribution's system ABI.
Building on a newer distribution can raise the minimum glibc or OpenSSL
version.

```bash
cargo fetch --locked
bash scripts/release-deps.sh appimage
bash scripts/appimage.sh
```

The two outputs are in `target/packages`. For a Windows build, follow the
[MinGW instructions](build.md#build-the-previews-on-x86-64-linux). The
workflow runs the pinned installer on Windows and transfers the development
files and runtime libraries to `target/cross-tools/gst/windows` on Linux.
Only the final `desktop-candidates` artifact contains release packages.

## Android signing

Follow the [Android build instructions](build.md#build-the-previews-on-x86-64-linux)
through the SDK and Skia downloads. Use the unsigned build mode for releases.
Set the version to the tag without the leading `v` and increase the version
code for every update.

```bash
export TALK_VERSION=0.1.0-beta.1 TALK_ANDROID_VERSION_CODE=1
bash android/build.sh arm64 --unsigned-release
```

The unsigned file in `target/android-unsigned/` uses application ID
`io.github.akstrfn.talknative`. The local preview has a different identity.
After building the [media test Activity](../scripts/cross/README.md#android),
run `bash scripts/cross/test.sh android arm64 "$TALK_VERSION"` to check a
test-signed copy on the isolated emulator.
Keep the release keystore outside the checkout with a secure backup.
Sign offline with a long-lived key. Enter passwords interactively.

```bash
tools="$ANDROID_HOME/build-tools/36.0.0"
name="Talk-Native-$TALK_VERSION-android-arm64"
apk="target/android-unsigned/$name.apk"
"$tools/apksigner" sign --ks "$RELEASE_KEYSTORE" --ks-key-alias "$RELEASE_ALIAS" \
    --v4-signing-enabled false --out "$apk" "target/android-unsigned/$name-unsigned.apk"
"$tools/apksigner" verify --verbose --print-certs "$apk"
"$tools/zipalign" -c -P 16 4 "$apk"
```

Check the certificate fingerprint against the previous release. Test a clean
install and an update on a device with this identity. Only the signed
`$name.apk` goes into the release.

## Third-party components

- The packaging scripts collect dependency notices from locked Cargo
  metadata and [supplemental notices](../archlinux/NOTICE). Review changes
  to the lockfile and SDK versions before updating any allowlist or hash.
  Keep the [Slint attribution](https://slint.dev/legal/royalty-free/2.0/)
  visible under **Settings → About Talk Native**.
- The AppImage uses system media libraries. Its runtime source bundle
  contains the runtime build scripts, libfuse patch and source archives.
  To replace the runtime, rebuild it with the included instructions and
  use `appimagetool --runtime-file` on an extracted AppDir.
- Windows and Android include GStreamer and FFmpeg from the official SDK.
  Keep the SDK notices, including the LGPL terms, and provide the
  [matching sources](https://gstreamer.freedesktop.org/data/pkg/src/1.28.10/)
  and [build recipes](https://gitlab.freedesktop.org/gstreamer/cerbero/-/tree/1.28.10)
  beside the binaries. The Windows DLLs can be replaced in the extracted
  folder. To rebuild with modified libraries, build a compatible SDK with
  Cerbero and set `GSTREAMER_ROOT_MINGW_X86_64` or `GSTREAMER_ROOT_ANDROID`.
  [Rebuild the package](build.md#build-the-previews-on-x86-64-linux) and
  sign any modified APK with your own key. Preserve the ability to replace
  and debug the libraries under their terms.
- Check [FFmpeg's distribution guidance](https://ffmpeg.org/legal.html)
  and any applicable codec restrictions before distributing binaries.
