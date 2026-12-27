# Build and test

## Build and check on Linux

Use current stable Rust with Cargo, rustfmt and Clippy. Install the build
and runtime dependencies in the [Arch recipe](../archlinux/PKGBUILD) or their
equivalents, including the development files for OpenSSL, Fontconfig and
GStreamer 1.26 or newer. Include the GStreamer libav plugin for H.264
playback (`gst-libav` on Arch). The Linux build checks the required media
plugins and audio tools listed in the [media manifest](../crates/talk-desktop/media-elements.txt)
and [build script](../crates/talk-desktop/build.rs).

```bash
cargo fetch --locked --target "$(rustc --print host-tuple)"
export CARGO_NET_OFFLINE=true
cargo build --workspace --locked --offline
cargo fmt --all -- --check
cargo clippy --workspace --all-targets --locked --offline -- -D warnings
bash scripts/test-rust.sh
```

Linux builds include native calls, screen sharing and playback by default.
The `native` integration tests load the required GStreamer elements without
opening devices. The Slint compiler is a Cargo dependency.

## Isolated verification

Set `CARGO_BUILD_JOBS` to a positive integer to bound parallel compilation.
The Linux test wrapper runs Cargo offline with a disposable home and no host
display or session bus. Protocol tests use local synthetic servers. Native
Windows and macOS builds are separate CI jobs.

Run one Cargo command at a time. When sharing a checkout across reviews,
use a single lock, `CARGO_HOME="$PWD/target/cargo-home"` and
`CARGO_TARGET_DIR="$PWD/target/lead-verify"`. Set `CARGO_INCREMENTAL=0`,
`CARGO_PROFILE_DEV_DEBUG=0` and `CARGO_PROFILE_TEST_DEBUG=0` to reduce disk
usage. Check disk space before and after each run. Reassess at 6 GiB of
compiled output or less than 30 GiB free. When switching between source
exports, clean only first-party artifacts and verify which binary ran.

For the additional Linux gates, use the same Cargo target for all commands.
The native smoke needs KWin Wayland, dbus-python, PyGObject and wl-clipboard.
Run the smoke through its wrapper.

```bash
bash scripts/test-secret-service.sh
bash scripts/test-private-bus.sh
cargo build --offline --locked -p talk-desktop --example native_smoke
bash scripts/test-native.sh "${CARGO_TARGET_DIR:-target}/debug/examples/native_smoke"
```

The smoke checks a private Wayland clipboard and tray.
The release binary has no test flags.

## Build the previews on x86-64 Linux

Use stable Rust with Cargo, Python 3, pkg-config and `zip`. Fetch the dependencies once
with `cargo fetch --locked` in the repository root. The examples use rustup
to install each target’s standard library.

For Windows, install MinGW-w64 and `unzip`. Use the **development** setup
of the [GStreamer 1.28.10 MinGW x64 SDK](https://gstreamer.freedesktop.org/data/pkg/windows/1.28.10/mingw/gstreamer-1.0-mingw-x86_64-1.28.10.exe)
(SHA-256 `3f1babce27fb9d798c515da8cb23325c98283cfded38ca09f9b66a02ab0b2c80`).
Point `GSTREAMER_ROOT_MINGW_X86_64` to the SDK root containing `bin`, `lib`,
`libexec` and `share`. The default is `target/cross-tools/gst/windows`.
Run `rustup target add x86_64-pc-windows-gnu` and
`bash scripts/windows-preview.sh` to produce
`target/packages/Talk-Native-windows-x64.zip`. The package includes the selected
plugins, their runtime dependencies and notices.

For Android, set `ANDROID_HOME` to an SDK with platform 36, Build Tools
36.0.0 and NDK 30.0.16248370. Use JDK 17, Perl, Make, `rsvg-convert` and
`curl`. Choose `arm64` for a phone or `x86_64` for an x86_64 emulator. Install the
corresponding Rust target and fetch its Skia archive before the offline build.

Extract the `arm64` and/or `x86_64` directories from the
[GStreamer 1.28.10 Android universal SDK](https://gstreamer.freedesktop.org/data/pkg/android/1.28.10/gstreamer-1.0-android-universal-1.28.10.tar.xz)
(SHA-256 `3d009925764625f582ff6185af5b3e3083445ef23c6116b2c9576e069a9a56ad`).
Set `GSTREAMER_ROOT_ANDROID` to the directory containing those folders.
The default is `target/cross-tools/gst/android`.

```bash
arch=arm64  # or x86_64
case "$arch" in
    arm64) target=aarch64-linux-android ;;
    x86_64) target=x86_64-linux-android ;;
esac
rustup target add "$target"
mkdir -p target
skia=skia-binaries-30669978c3f39a73e8a7-${target}-ganesh-gl-jpegd-jpege-pdf-vulkan.tar.gz
curl -fL "https://github.com/rust-skia/skia-binaries/releases/download/0.157.0/$skia" -o "target/$skia"
bash android/build.sh "$arch"
```

The script checks the Skia archive's SHA-256, builds the native libraries,
checks imports against API 28, verifies 16 KiB alignment and signs `target/packages/Talk-android-arm64.apk` (the default) or
`target/packages/Talk-android-x86_64.apk` with a local test key.
Keep `target/android-preview/preview.p12` to install updates over an
existing preview. Removing the key requires uninstalling the old preview
before installing a build signed with a new key. Keep this test key out
of release builds.

See [isolated platform tests](../scripts/cross/README.md) and [release packaging](release.md) for additional checks.

## Personal Linux build

For local debugging, run `TALK_BUILD_DIAGNOSTICS=1 cargo build --release --frozen`
to include more detail automatically in saved sessions. Anyone running that
binary gets the extra logging. The distribution scripts clear this option.

The extra events cover call quality
about once a second, long media and UI delays, changes in the conditions
for marking a chat read, read timer activity, marker responses and changes
to the seen indicator. These events omit room and message identifiers.
Timestamps can reveal when you read or used the app.

Open **Info** and look for **Log: detailed**. Choose **Mark issue time**
when something goes wrong. You can minimize the call or mark it just
after hanging up. This queues an `issue marked` line in the same private
log. Note what you saw or heard so you can match it to the nearby events.
The app uploads nothing from the log. Detailed builds rotate at 4 MiB per
file and keep one previous file, `desktop.log.1`. The same opt-out and
temporary session rules apply.
