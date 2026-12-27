#!/usr/bin/env bash
# Runs inside test.sh. The disposable AVD has a 1080 x 2400 display at
# 420 dpi, gesture navigation and the stock API 36 Google APIs keyboard.
set -euo pipefail
umask 077
export ANDROID_HOME="$1" ANDROID_SDK_ROOT="$1" ANDROID_USER_HOME="$HOME/.android"
export ANDROID_AVD_HOME="$PWD/target/cross-tools/avd"
work=${TALK_SMOKE:?}
[[ $HOME == /tmp/talk-offscreen.*/home && -c /dev/kvm && ! -e /dev/bus/usb ]]
[[ $(ip -o link show | wc -l) == 1 && ! -e /run/user ]]
case "$2" in
    x86_64) abi=x86_64 ;;
    arm64) abi=arm64-v8a ;;
    *) exit 2 ;;
esac
export PATH="$ANDROID_HOME/platform-tools:$ANDROID_HOME/emulator:/usr/bin"
tools="$ANDROID_HOME/build-tools/36.0.0"
platform="$ANDROID_HOME/platforms/android-36/android.jar"
package=app.talknative.preview
guest=app.talknative.mediatests
suite="target/android-tests/Talk-media-tests-$abi.apk"
client="target/packages/Talk-android-$2.apk"
mkdir -p "$ANDROID_USER_HOME" "$work/classes"

sign_test_copy() {
    "$tools/apksigner" sign --ks target/android-preview/preview.p12 --ks-pass pass:android \
        --v4-signing-enabled false --out "$2" "$1"
}
if [[ -n ${3:-} ]]; then
    [[ $3 =~ ^[0-9]+\.[0-9]+\.[0-9]+(-[a-zA-Z0-9.-]+)?$ ]]
    package=io.github.akstrfn.talknative
    client="$work/client.apk"
    sign_test_copy "target/android-unsigned/Talk-Native-$3-android-$2-unsigned.apk" "$client"
fi
[[ -s $suite && -s $client ]]

device() { adb -s emulator-5554 "$@" </dev/null; }
tap() { device shell input tap "$1" "$2"; }
launch() { device shell am start -W -n "$package/app.talknative.preview.TalkActivity"; sleep 3; }
foreground() { grep -q "mCurrentFocus=.*$package/.*TalkActivity" <<<"$(device shell dumpsys window)"; }
event() {
    local attempt
    for ((attempt=0; attempt<${3:-120}; attempt++)); do
        if [[ $(grep -cx "$1" "$work/events" || true) -ge ${2:-1} ]]; then return; fi
        sleep .1
    done
    echo "Missing Android event $1" >&2
    tail -14 "$work/events" >&2
    exit 1
}
finish() {
    if [[ $1 != 0 ]]; then
        echo "Android smoke failed near line $2" >&2
        device shell dumpsys media_projection | head -6 || true
        device shell dumpsys activity services "$package" | grep 'isForeground=true' || true
        device logcat -d -s MediaProjectionManagerService MediaProjection RustStdoutStderr AndroidRuntime \
            >"$work/platform.log" || true
        device exec-out screencap -p >"$work/failure.png" || true
        grep -m 1 'mCurrentFocus=' <<<"$(device shell dumpsys window)" || true
        tail -10 "$work/events" >&2
    fi
    device emu kill >/dev/null 2>&1 || kill "$emu" 2>/dev/null || true
    wait "$emu" || true
    adb kill-server || true
}
adb start-server
emulator -avd Talk_API_36 -read-only -port 5554 -accel on -gpu software -no-window \
    -no-snapshot -no-boot-anim -no-audio -camera-back none -camera-front emulated \
    -no-metrics >"$work/emulator.log" 2>&1 &
emu=$!
failure_line=
trap 'failure_line=$LINENO' ERR
trap 'finish "$?" "${failure_line:-$LINENO}"' EXIT

# Handle the exact loopback login URL locally. Never invoke a real browser.
"$tools/aapt2" link -I "$platform" --manifest scripts/cross/browser/AndroidManifest.xml -o "$work/base.apk"
javac --release 11 -classpath "$platform" -d "$work/classes" scripts/cross/browser/Browser.java
"$tools/d8" --min-api 28 --lib "$platform" --output "$work" "$work/classes/test/local/browser/Browser.class"
(cd "$work" && zip -q base.apk classes.dex)
sign_test_copy "$work/base.apk" "$work/browser.apk"

for _ in {1..120}; do
    kill -0 "$emu" || { tail -12 "$work/emulator.log" >&2; exit 1; }
    if [[ $(device shell getprop sys.boot_completed 2>/dev/null) == 1 ]]; then break; fi
    sleep 1
done
[[ $(device shell getprop sys.boot_completed) == 1 ]]
[[ $(device shell wm size) == "Physical size: 1080x2400" ]]
[[ $(device shell wm density) == "Physical density: 420" ]]
device shell input keyevent 82
sleep 3
device install -r "$suite"
device logcat -c
device shell am start -W -n "$guest/app.talknative.preview.TalkActivity"
for _ in {1..100}; do
    device logcat -d -s RustStdoutStderr libc >"$work/media.log"
    if grep -Eq 'screen passed|panicked at|Fatal signal' "$work/media.log"; then break; fi
    sleep 1
done
grep -E 'Talk media checks:|mesh=|panicked at|assertion failed|Fatal signal|media error' "$work/media.log"
grep -q 'Talk media checks: WebRTC and screen passed' "$work/media.log"
device shell am force-stop "$guest"
device install -r "$work/browser.apk"
device shell cmd role add-role-holder --user 0 android.app.role.BROWSER test.local.browser
device reverse tcp:17891 tcp:17891
device reverse tcp:17892 tcp:17892
printf 'synthetic upload' >"$work/test.txt"
device push "$work/test.txt" /sdcard/Download/test.txt
device shell am broadcast -a android.intent.action.MEDIA_SCANNER_SCAN_FILE -d file:///sdcard/Download/test.txt
device install -r "$client"
device shell pm clear "$package"
device logcat -c
launch
grep -Fq "primaryCpuAbi=$abi" <<<"$(device shell dumpsys package "$package")"
sign_in() {
    tap 350 655
    sleep 1
    # Separate the keystrokes to let the IME finish each edit.
    for part in "$1" : // 127 . 0 . 0 . 1 : 1 7 8 9 "$2"; do device shell input text "$part"; sleep .2; done
    device shell input keyevent ENTER
}
sign_in https 2
event tls-rejected
device shell am force-stop "$package"
launch
sign_in http 1
event opener
# Let Android stop the Activity before reclaiming its process. The browser
# still holds the original task and has not granted access yet.
sleep 3
grep -q 'mCurrentFocus=.*test.local.browser/' <<<"$(device shell dumpsys window)"
pid=$(device shell pidof "$package")
if [[ $abi == arm64-v8a ]]; then
    device shell am kill --user 0 "$package"
    for _ in {1..50}; do
        if ! device shell pidof "$package" >/dev/null; then break; fi
        sleep .1
    done
    [[ -z $(device shell pidof "$package") ]]
fi
touch "$work/grant"
event history 1 300
if [[ $abi == arm64-v8a ]]; then
    [[ $(device shell pidof "$package") != "$pid" ]]
else
    [[ $(device shell pidof "$package") == "$pid" ]]
fi
[[ $(grep -cx opener "$work/events") == 1 && $(grep -cx approved "$work/events") == 1 ]]
sleep 2
tap 557 1309  # allow notifications
sleep 1
device shell am force-stop "$package"
launch
event authenticated 2
event history 2

# Opening the room leaves the keyboard closed. One tap must keep it open
# through the first animation, even if Android reports a zero-height frame.
keyboard_visible() { grep -q 'mInputShown=true' <<<"$(device shell dumpsys input_method)"; }
if keyboard_visible; then echo "Keyboard opened on room entry" >&2; exit 1; fi
tap 400 2250
sleep 1
keyboard_visible
tap 418 1420
sleep .5
# Type HiLocal on the on-screen keyboard, including both Shift presses.
tap 85 2024
tap 644 1871
tap 810 1717
tap 84 2024
tap 966 1872
tap 910 1720
tap 428 2025
tap 112 1868
tap 967 1869
sleep 1
# Dismissal must release the editor. A subsequent hardware key must
# leave the draft unchanged. The server checks its exact contents.
device shell input keyevent BACK
sleep 1
if keyboard_visible; then echo "Keyboard stayed open after Back" >&2; exit 1; fi
device shell input keyevent KEYCODE_X
sleep 1
if keyboard_visible; then echo "Hardware key reopened the dismissed keyboard" >&2; exit 1; fi
# Also cover a key immediately before the user refocuses the editor.
device shell input keyevent KEYCODE_X
tap 400 2250
sleep 1
keyboard_visible
tap 985 1420
event posted
event echo
sleep 1
if keyboard_visible; then
    device shell input keyevent BACK
    sleep .8
fi

# The only file on this disposable AVD is our text document.
tap 91 2250
sleep 2
tap 300 632
sleep 1
tap 185 1294
event file
event share
sleep 2

# A grant delivered after Home must not start a pending recording.
tap 990 2250
sleep 2
grep -q 'mCurrentFocus=.*GrantPermissionsActivity' <<<"$(device shell dumpsys window)"
device shell input keyevent HOME
sleep 2
device shell pm grant "$package" android.permission.RECORD_AUDIO
launch
foreground
device shell cmd appops get "$package" RECORD_AUDIO >"$work/microphone.log"
# Only the UID permission mode should be present. Any recorded operation
# adds a separate line, as checked below during an explicit recording.
[[ $(cat "$work/microphone.log") == "Uid mode: RECORD_AUDIO: foreground" ]]
device shell am force-stop "$package"
device shell pm revoke "$package" android.permission.RECORD_AUDIO
launch
event authenticated 3

# Accepting the prompt without leaving the app should start recording.
tap 990 2250
sleep 2
tap 557 1230
sleep 4
device shell cmd appops get "$package" RECORD_AUDIO >"$work/recording.log"
grep -qE '^[[:space:]]*RECORD_AUDIO:.*(running|time=)' "$work/recording.log"
device exec-out screencap -p >"$work/voice.png"
tap 257 2228
sleep 1
tap 965 2227
event voice-wave
event share 2
sleep 2

camera() {
    local state
    state=$(device shell dumpsys media.camera)
    grep -Fq "Client package: $package" <<<"$state"
}
services() { device shell dumpsys activity services "$package"; }
projection() { grep -Fq "($package, uid=" <<<"$(device shell dumpsys media_projection)"; }
projection_size() {
    local displays
    for _ in {1..20}; do
        displays=$(device shell dumpsys display)
        if grep -Eq "DisplayDeviceInfo.*\"Talk Native\".*$1," <<<"$displays"; then
            projection
            camera
            return
        fi
        sleep .3
    done
    echo "Missing Talk Native virtual display at $1" >&2
    exit 1
}
# Inspect current controls and the active player. Android also retains
# historical mode transitions in dumpsys after all calls have finished.
audio_state() {
    device shell dumpsys audio | grep -E 'Actual mode =|mAudioModeOwner:|Applied Preferred communication device:|AudioPlaybackConfiguration.*state:started' >"$work/audio-$1.log"
}
in_call_audio() {
    local pid
    pid=$(device shell pidof "$package")
    audio_state "$1"
    grep -q 'Actual mode = MODE_IN_COMMUNICATION' "$work/audio-$1.log"
    grep -Fq "mMode=MODE_IN_COMMUNICATION, mPid=$pid," "$work/audio-$1.log"
    grep -Eq "/$pid state:started.*usage=USAGE_VOICE_COMMUNICATION" "$work/audio-$1.log"
}
released_audio() {
    audio_state "$1"
    grep -q 'Actual mode = MODE_NORMAL' "$work/audio-$1.log"
    grep -q 'mMode=MODE_NORMAL, mPid=0,' "$work/audio-$1.log"
    grep -q 'Applied Preferred communication device: null' "$work/audio-$1.log"
    if grep -q 'usage=USAGE_VOICE_COMMUNICATION' "$work/audio-$1.log"; then
        echo "Call playback still active" >&2
        exit 1
    fi
}
# Exercise runtime prompts, then release the preview on Home.
tap 910 202  # Call
sleep 2
tap 557 1230
sleep 5
camera
device exec-out screencap -p >"$work/portrait.png"
device shell cmd window user-rotation lock 1
sleep 3
camera
device exec-out screencap -p >"$work/landscape.png"
device shell cmd window user-rotation lock 0
sleep 3
camera
device shell input keyevent HOME
sleep 2
if camera; then echo "Background preview still running" >&2; exit 1; fi
launch
tap 910 202  # Call
sleep 4
camera
# Select and test Speakerphone, then join on the explicit route.
tap 922 1769
sleep .6
tap 640 1877
sleep .6
tap 250 1770
sleep 2
released_audio test
tap 910 1860
event join-7
sleep 2
grep -q 'isForeground=true foregroundId=21' <<<"$(services)"
in_call_audio call
grep -q 'Applied Preferred communication device: .*type:speaker ' "$work/audio-call.log"
# Switching back to the system route should retain the call audio mode.
tap 613 2250
sleep 1
tap 950 729
sleep .6
tap 677 730
sleep 1
in_call_audio system
grep -q 'Applied Preferred communication device: null' "$work/audio-system.log"
tap 944 374
sleep 1
camera
device shell input keyevent HOME
sleep 2
camera
launch

# Exercise fresh consent, cancellation, capture and release within the AVD.
share_dialog() {
    tap 490 2250
    for _ in {1..20}; do
        if grep -E 'mCurrentFocus=.*com.android.systemui' <<<"$(device shell dumpsys window)"; then
            sleep .8
            return
        fi
        sleep .3
    done
    echo "Missing MediaProjection permission prompt" >&2
    exit 1
}
share_dialog
tap 697 1671
sleep 2
if projection; then echo "Capture after cancellation" >&2; exit 1; fi
share_dialog
tap 883 1183
sleep .6
tap 469 1385
sleep .6
device exec-out screencap -p >"$work/grant.png"
tap 899 1670
sleep 5
projection_size '576 x 1280'
device exec-out screencap -p >"$work/sharing.png"
# Rotate both ways during one grant. The capture must follow the display
# without another prompt, losing the camera or dropping call audio.
device shell cmd window user-rotation lock 1
projection_size '1280 x 576'
sleep 2
in_call_audio landscape
device shell cmd window user-rotation lock 0
projection_size '576 x 1280'
sleep 2
in_call_audio portrait
tap 490 2250
sleep 2
if projection; then echo "Capture did not stop" >&2; exit 1; fi
# Cache the joined state before leaving. A new invitation in that room
# must refresh the old membership before it can ring.
event joined-room 1 550
tap 795 2250
event leave
event deactivate
sleep 2
released_audio left
if camera || grep -q 'isForeground=true' <<<"$(services)"; then
    echo "Call devices or foreground services still active" >&2
    exit 1
fi

# Only the disposable guest may deliver notifications. Verify both
# background routes, then dismiss the invitation from the app.
notification() { grep -Fq "|$package|$1|" <<<"$(device shell cmd notification list)"; }
await_notification() {
    for _ in {1..25}; do
        if notification "$1"; then return; fi
        sleep .6
    done
    echo "Missing Android notification $1" >&2
    exit 1
}
fixture() { curl --fail --silent --noproxy '*' -X POST "http://127.0.0.1:17891/fixture/$1" >/dev/null; }
sleep 2
device shell input keyevent HOME
sleep 2
fixture message
await_notification 20
fixture ring
event invited
event invited-room
await_notification 22
launch
device exec-out screencap -p >"$work/incoming.png"
tap 314 1447
event decline
sleep 1
if notification 22; then echo "Stale incoming call" >&2; exit 1; fi

# When an incoming card covers the stop button, recording must end.
# After declining we should already be in review and able to send once.
tap 990 2250
sleep 3
fixture ring
await_notification 22
sleep 1
tap 314 1447
event decline 2
sleep 2
device exec-out screencap -p >"$work/interrupted.png"
tap 965 2227
event voice-wave 2
event share 3
sleep 2

# A live device preview must close if the room loses publishing rights.
tap 910 202  # Call
sleep 4
camera
fixture restrict
for _ in {1..55}; do
    if grep -qx restricted "$work/events"; then break; fi
    sleep 1
done
event restricted
sleep 2
if camera; then echo "Camera active after room revocation" >&2; exit 1; fi
fixture restore

# Now explicitly deny both permissions. The same saved account must still
# be able to join in receive-only mode and publish no device capability.
device shell am force-stop "$package"
device shell pm revoke "$package" android.permission.CAMERA
device shell pm revoke "$package" android.permission.RECORD_AUDIO
launch
event authenticated 4
sleep 2
tap 910 202  # Call
sleep 2
tap 549 1537
sleep 1
tap 549 1537
sleep 2
if camera; then echo "Camera active after denial" >&2; exit 1; fi
device exec-out screencap -p >"$work/denied.png"
tap 902 1360
event join-1
sleep 2
grep -q 'isForeground=true foregroundId=21.*types=0x00000002' <<<"$(services)"
tap 665 2250  # With no camera or mic controls, Leave moves toward the center.
event leave 2
event deactivate 2
sleep 2

# Open an authenticated DAV video via Shared items. The two bands in
# testsrc2 distinguish rendered frames from an empty player or thumbnail.
fixture video
sleep 2
tap 1013 202  # Details
sleep 1
tap 905 374
sleep 1
tap 559 886  # First recent attachment below the category tabs.
event verify-video
event video
playback() {
    local colors
    for _ in {1..20}; do
        device exec-out screencap -p >"$work/playing.png"
        colors=$(magick "$work/playing.png" -format '%[hex:p{637,1151}] %[hex:p{732,1151}]' info:)
        if [[ $colors =~ ^[EF].[01].[EF].*\ [01].[EF].[EF] ]]; then return; fi
        sleep .4
    done
    echo "Missing magenta and cyan bands from Shared video" >&2
    exit 1
}
playback

# Check the actual layer after each Back. The viewer used to close twice
# when the system gesture began over Close. Shared has a blue selected tab
# and a dimmed chat. The chat is white and the room list has a gray rail.
layer() {
    local colors
    sleep 1
    foreground
    device exec-out screencap -p >"$work/$1.png"
    colors=$(magick "$work/$1.png" -format '%[hex:p{820,374}] %[hex:p{20,376}]' info:)
    if [[ $colors != "$2"*\ "$3"* ]]; then
        echo "Unexpected Android layer after $1 ($colors)" >&2
        exit 1
    fi
}
device shell input swipe 1034 207 378 207 300
layer from-viewer 006BA6 9FA7B0
device shell input keyevent BACK
layer from-shared FFFFFF FFFFFF
tap 1013 202  # Details
sleep 1
device shell input swipe 1 1240 670 1240 300
layer from-details FFFFFF FFFFFF
tap 66 202  # Chats
layer from-room F3F6FA F3F6FA
tap 997 2250
sleep 1
tap 834 550
sleep 1
tap 848 730
sleep 2
device shell am force-stop "$package"
launch
foreground
[[ $(grep -cx authenticated "$work/events") == 4 ]]
device shell pidof "$package"
if grep -qE 'Fatal signal|FATAL EXCEPTION' <<<"$(device logcat -b crash -d)"; then
    echo "Android crash during smoke test" >&2
    exit 1
fi
