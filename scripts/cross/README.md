# Test the local packages

Build the [Windows ZIP or Android APK](../../docs/build.md#build-the-previews-on-x86-64-linux)
first. From the repository root, use `bash scripts/cross/test.sh` with
one platform per run. It creates private PID and network namespaces,
a disposable home, a nonactivating session bus and a synthetic Talk
server on numeric loopback. A fake browser accepts only its login URL.
Before the normal login test, a local TLS server sends only a leaf
certificate from an unknown issuer. The client must reject the connection
before sending any login data. The test uses disposable certificates
and leaves the host trust store untouched.
On Android the browser stays in front while Talk is stopped. The ARM64 check
reclaims the background process before granting access. The x86_64 check
keeps it alive. Both must open the browser once and collect one approval.
The test restarts the packaged app and requires a second authenticated
session from the same login. It checks the echoed text, exact file bytes,
WAV upload, destination room and call lifecycle against server events.

Use a Linux host with Bash, Python 3, OpenSSL, bubblewrap, iproute2, D-Bus,
coreutils, ImageMagick and zip/unzip. The network namespace must contain
only loopback.
There is no fallback to the host session. Set `TALK_KEEP_SMOKE=1` for
a private directory of synthetic traces under `target/` when diagnosing
a failure. These directories include copies of the unpacked Windows
package or Android screenshots. Ordinary runs discard them.

Generate the synthetic clips once with FFmpeg in an empty directory.
Both UI checks play the MP4. Android also checks WebM and audio alone.

```bash
export TALK_CLIPS="$PWD/target/cross-clips"
mkdir -p "$TALK_CLIPS"
sources=(-f lavfi -i testsrc2=size=480x270:rate=24 -f lavfi -i sine=frequency=440 -t 2)
ffmpeg -v error -n "${sources[@]}" -c:v libx264 -pix_fmt yuv420p -c:a aac "$TALK_CLIPS/test.MP4"
ffmpeg -v error -n "${sources[@]}" -c:v libvpx -c:a libopus "$TALK_CLIPS/test.WebM"
ffmpeg -v error -n -i "$TALK_CLIPS/test.MP4" -vn -c:a copy "$TALK_CLIPS/only.MP4"
```

## Windows

Install Wine, KWin Wayland, Xwayland, xdotool, PipeWire,
WirePlumber, pipewire-pulse and pactl. Keep the Windows GNU Rust target
and MinGW linker available for the test browser.

```bash
bash scripts/cross/test.sh windows
```

The check launches `Talk.cmd` in a fresh Wine prefix with virtual speakers
and microphone. It uses the native file chooser and exercises voice recording,
joining without a camera, switching WASAPI input and output, screen
sharing, incoming call decline, startup registration,
hidden autostart, tray activation, startup removal, logout and restart.
It checks the default Cancel action, the rendered sharing indicator and
playback of the MP4 through Shared items. Wine can exercise GDI capture
on a single virtual display. Confirm Media Foundation cameras, Direct3D
capture with multiple monitors, notification delivery and tray recovery
on native Windows.

## Android

Use the SDK from the build instructions, adb, curl and a host
with read/write access to `/dev/kvm`. The UI test uses the API 36 Google
APIs x86_64 image, Pixel 6 at 1080 × 2400 and 420 dpi, gesture navigation
and the stock keyboard. The ARM64 package requires the image's ARM64
translation support. Create a dedicated empty AVD once. Never point
the test at a personal AVD.

```bash
export PATH="$ANDROID_HOME/cmdline-tools/latest/bin:$PATH"
export ANDROID_AVD_HOME="$PWD/target/cross-tools/avd"
mkdir -p "$ANDROID_AVD_HOME"
sdkmanager "platform-tools" "emulator" "system-images;android-36;google_apis;x86_64"
echo no | avdmanager create avd --name Talk_API_36 --device pixel_6 \
    --package 'system-images;android-36;google_apis;x86_64'
```

Build both the separate media test Activity and the client for the desired
ABI. Only the test Activity contains the generated clips. Its manifest
omits microphone and camera permissions. The client uses its own package
ID and asks for runtime permissions in the disposable emulator.

```bash
arch=x86_64  # repeat with arm64
TALK_CLIPS="$PWD/target/cross-clips" bash android/build.sh "$arch" --media-tests
bash android/build.sh "$arch"
bash scripts/cross/test.sh android "$arch"
```

To test the [unsigned release](../../docs/release.md#android-signing) instead,
build the same media test Activity and pass the version as the last argument,
for example `bash scripts/cross/test.sh android arm64 0.1.0-beta.1`.
The harness signs a disposable copy with the preview key and checks the
release application ID. The original APK stays unsigned.

The native suite runs with the Android VM, generated media and silent
sinks. It exercises codec availability, mute, camera rotation, recording,
playback, paused seek and replay, packet loss, WebRTC audio and video in
both directions, one-way publishing, and a separate screen stream over
loopback. The app check uses `-read-only`, no snapshots, no host audio,
an emulated front camera
and adb reverse to the isolated server. It covers the permission dialogs,
Home during a pending microphone prompt, rotation, call resumption,
the active-call service, speakerphone selection, in-call audio routing,
release of the audio mode and projection consent. During a share the check
rotates to landscape and back and verifies the virtual display dimensions,
the camera owner and the active audio route. It also checks
background alerts, interruptions, room permission changes and listen-only
joining. After video playback from Shared items it checks which layer is
visible after a right-edge gesture, hardware Back and a left-edge gesture,
then checks logout and a final cold launch. System dialog or keyboard
changes may require updating the test coordinates. The checks do not cover
a physical phone's camera orientation, sound quality, Bluetooth routing or
vendor power management.
