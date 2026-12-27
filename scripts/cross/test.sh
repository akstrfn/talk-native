#!/usr/bin/env bash
# Run only disposable instances. Restrict every browser, media and ADB
# operation to the private session with no interfaces except loopback.
set -euo pipefail
umask 077
cd "$(dirname "$0")/../.."

if [[ ${1:-} != --private ]]; then
    case "${1:-}" in
        windows)
            devices=()
            sdk=none
            ;;
        android)
            sdk=$(realpath -e "${ANDROID_HOME:?Set ANDROID_HOME}")
            avd="$PWD/target/cross-tools/avd"
            [[ -f $avd/Talk_API_36.ini && -c /dev/kvm ]]
            devices=(--dev-bind /dev/kvm /dev/kvm --bind "$avd" "$avd")
            ;;
        *) echo "Usage: bash scripts/cross/test.sh windows | android [x86_64|arm64 [release-version]]" >&2; exit 2 ;;
    esac
    [[ -s target/cross-clips/test.MP4 ]] || {
        echo "Generate the testsrc2 clip first (scripts/cross/README.md)." >&2
        exit 2
    }
    work=$(mktemp -d "$PWD/target/cross-smoke.XXXXXXXX")
    if [[ ${TALK_KEEP_SMOKE:-0} == 1 ]]; then
        echo "Synthetic smoke traces in $work"
    else
        trap 'rm -rf -- "$work"' EXIT
    fi
    bwrap --die-with-parent --unshare-user --unshare-pid --unshare-net \
        --ro-bind / / --proc /proc --dev /dev --tmpfs /tmp --tmpfs /run \
        "${devices[@]}" --bind "$work" "$work" \
        bash scripts/offscreen-test.sh bash scripts/cross/test.sh --private "$work" "$sdk" "$@"
    exit
fi

work=$2
sdk=$3
[[ $HOME == /tmp/talk-offscreen.*/home && $work == "$PWD"/target/cross-smoke.* ]]
[[ -z ${DISPLAY:-} && -z ${WAYLAND_DISPLAY:-} && ! -e /dev/snd && ! -e /dev/bus/usb ]]
[[ $(ip -o link show | wc -l) == 1 ]]
grep -qw UP <<<"$(ip -o link show dev lo)"
export TALK_TEST_ROOT="${HOME%/home}" TALK_SMOKE="$work"
cat > "$HOME/session.conf" <<END
<busconfig>
<type>session</type><listen>unix:path=$XDG_RUNTIME_DIR/bus</listen><auth>EXTERNAL</auth>
<policy context="default"><allow send_destination="*"/><allow receive_sender="*"/><allow own="*"/></policy>
</busconfig>
END
TALK_SMOKE_PLATFORM="$4" python3 -u scripts/cross/server.py > "$work/events" &
server=$!
trap 'kill "$server" 2>/dev/null || true' EXIT
for _ in {1..100}; do
    grep -qx waiting "$work/events" && break
    sleep .05
done
grep -qx waiting "$work/events"
bus=(dbus-run-session --config-file "$HOME/session.conf" --)
case "$4" in
    windows)
        unzip -q target/packages/Talk-Native-windows-x64.zip -d "$work"
        rustc --edition 2024 --target x86_64-pc-windows-gnu -C linker=x86_64-w64-mingw32-gcc \
            scripts/cross/browser/win.rs -o "$work/opener.exe"
        join="join-3"  # Virtual microphone, no camera.
        timeout --kill-after=5 150 "${bus[@]}" python3 scripts/cross/windows.py
        ;;
    android)
        join="join-7"  # Virtual microphone and emulated camera.
        timeout --kill-after=5 420 "${bus[@]}" bash scripts/cross/android.sh "$sdk" "${5:-x86_64}" "${6:-}"
        ;;
    *) exit 2 ;;
esac
! grep -Eq '^(REJECTED|wrong-destination|unexpected-)' "$work/events" || exit 1
[[ $(grep -cx start "$work/events") == 1 && $(grep -cx authenticated "$work/events") -ge 2 ]]
for event in tls-rejected opener approved history posted echo file share voice-wave activate call-settings "$join" leave deactivate verify-video video; do
    grep -qx "$event" "$work/events" || { echo "Missing smoke event $event" >&2; exit 1; }
done
printf 'Passed %s package smoke\n' "$4"
