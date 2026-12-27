#!/usr/bin/env bash
# Private virtual desktop for measure-chat.py. Rust lifecycle smoke: test-native.sh.
# The outer process creates a private temporary HOME, XDG dirs, D-Bus session
# and KWin virtual compositor. It does not use the host Wayland socket, the host
# D-Bus session or the host profile. Everything below SMOKE_ROOT belongs to this
# invocation and is removed on exit unless NATIVE_PREVIEW_KEEP_ARTIFACTS=1.
set -euo pipefail

script_path=$(readlink -f -- "$0")
repo_root=$(CDPATH='' cd -- "$(dirname -- "$script_path")/.." && pwd)
if [ "${NATIVE_PREVIEW_SMOKE_INNER:-0}" = "1" ]; then
    root=${SMOKE_ROOT:?}
    binary=${NATIVE_PREVIEW_BINARY:?}
    kwin_size=(1200 900)
    kwin_log="$root/kwin.log"
    preview_log="$root/preview.log"
    socket="native-preview-$$"
    kwin_pid=""

    # True only while kwin_pid still refers to this invocation's KWin. The
    # unique socket in /proc keeps a reaped and reused PID from being killed.
    # shellcheck disable=SC2329 # called by the EXIT trap's cleanup function
    kwin_running()
    {
        [ -n "$kwin_pid" ] || return 1
        local cmdline
        cmdline=$(tr '\0' ' ' 2>/dev/null <"/proc/$kwin_pid/cmdline") || return 1
        [[ $cmdline == *"--socket $socket"* ]]
    }

    # The only KWin teardown path: the EXIT trap. No other branch kills KWin.
    # shellcheck disable=SC2329 # invoked through the EXIT trap
    cleanup_inner()
    {
        status=$?
        set +e
        if kwin_running; then
            kill -TERM "$kwin_pid" 2>/dev/null
            for ((i = 0; i < 40; ++i)); do
                kwin_running || break
                sleep 0.05
            done
            if kwin_running; then
                kill -KILL "$kwin_pid" 2>/dev/null
            fi
            wait "$kwin_pid" 2>/dev/null
        fi
        kwin_pid=""
        exit "$status"
    }
    trap cleanup_inner EXIT

    kwin_wayland --virtual --socket "$socket" --width "${kwin_size[0]}" --height "${kwin_size[1]}" \
        --scale 1 --no-lockscreen --no-global-shortcuts >"$kwin_log" 2>&1 &
    kwin_pid=$!

    ready=""
    for ((i = 0; i < 200; ++i)); do
        if [ -S "$XDG_RUNTIME_DIR/$socket" ]; then
            ready=1
            break
        fi
        # The child may not have exec'd KWin yet. Check identity only for teardown.
        kill -0 "$kwin_pid" 2>/dev/null || break
        sleep 0.05
    done
    if [ -z "$ready" ]; then
        echo "native-preview: private KWin did not create $XDG_RUNTIME_DIR/$socket" >&2
        cat "$kwin_log" >&2
        exit 1
    fi

    WAYLAND_DISPLAY="$socket" timeout --kill-after=2 32 python3 \
        "$repo_root/scripts/measure-chat.py" "$binary" --private-sample "${NATIVE_PREVIEW_MEASURE:?}" \
        >"$preview_log"
    exit 0
fi

for tool in dbus-run-session kwin_wayland timeout ldd; do
    if ! command -v "$tool" >/dev/null 2>&1; then
        echo "native-preview: $tool is required" >&2
        exit 2
    fi
done
binary=${1:?expected a native executable}
[[ -x $binary && ${2:-} == --measure=?* && $# == 2 ]] || exit 2
measure=${2#--measure=}
binary=$(readlink -f -- "$binary")

if ! linkage=$(ldd "$binary" 2>&1); then
    echo "native-preview: ldd failed for $binary" >&2
    printf '%s\n' "$linkage" >&2
    exit 1
fi
if grep -q 'not found' <<< "$linkage"; then
    echo "native-preview: preview has unresolved shared libraries:" >&2
    printf '%s\n' "$linkage" >&2
    exit 1
fi
if grep -Eiq 'libQt[0-9]' <<< "$linkage"; then
    echo "native: target links against Qt:" >&2
    printf '%s\n' "$linkage" >&2
    exit 1
fi
echo "native: ldd shows no Qt libraries"

cleanup_outer()
{
    status=$?
    set +e
    if [ "${NATIVE_PREVIEW_KEEP_ARTIFACTS:-0}" = "1" ]; then
        echo "native-preview: artifacts kept in $root" >&2
    else
        rm -rf -- "$root"
    fi
    exit "$status"
}
# A fixed /tmp alphanumeric tray root needs no XML escaping in the bus config;
# 0700, EXTERNAL auth and no service dirs keep it private and non-activating.
root=$(mktemp -d /tmp/talk-private-bus.XXXXXXXX)
trap cleanup_outer EXIT

chmod 700 "$root"
mkdir -p "$root/home" "$root/run" "$root/config" "$root/cache" "$root/data" \
    "$root/state" "$root/tmp"
chmod 700 "$root/run" "$root/config"
printf '<busconfig><type>session</type><listen>unix:path=%s/run/bus</listen><auth>EXTERNAL</auth><policy context="default"><allow send_destination="*"/><allow receive_sender="*"/><allow own="*"/></policy></busconfig>\n' "$root" >"$root/session.conf"
chmod 600 "$root/session.conf"
dbus_config=(--config-file "$root/session.conf")
session_log="$root/session.log"

dbus_status=0
env -i \
    PATH="$PATH" \
    HOME="$root/home" \
    TMPDIR="$root/tmp" \
    XDG_RUNTIME_DIR="$root/run" \
    XDG_CONFIG_HOME="$root/config" \
    XDG_CACHE_HOME="$root/cache" \
    XDG_DATA_HOME="$root/data" \
    XDG_STATE_HOME="$root/state" \
    DBUS_SYSTEM_BUS_ADDRESS="unix:path=$root/run/no-system-bus" \
    XDG_SESSION_TYPE=wayland \
    WINIT_UNIX_BACKEND=wayland \
    DISPLAY= \
    LANG=C.UTF-8 \
    NATIVE_PREVIEW_SMOKE_INNER=1 \
    SMOKE_ROOT="$root" TALK_TEST_ROOT="$root" \
    NATIVE_PREVIEW_BINARY="$binary" \
    NATIVE_PREVIEW_MEASURE="$measure" \
    timeout --kill-after=3 45 dbus-run-session "${dbus_config[@]}" -- \
    python3 "$repo_root/tests/native/fake_secret_service.py" "$script_path" \
    >"$session_log" 2>&1 || dbus_status=$?

if [ "$dbus_status" -ne 0 ]; then
    echo "native-preview: smoke failed (status $dbus_status)" >&2
    tail -n 80 "$session_log" >&2
    exit "$dbus_status"
fi

grep '^native-connected:' "$root/preview.log"
