#!/usr/bin/env bash
# Pass the compiled native_smoke example. The release executable has no test flags.
set -euo pipefail
cd "$(dirname "$0")/.."
if [[ ${1:-} != --inside ]]; then
    exe=$(realpath "${1:?expected native_smoke executable}")
    exec bash scripts/offscreen-test.sh bash scripts/private-dbus-test.sh bash scripts/test-native.sh --inside "$exe"
fi
root=${TALK_TEST_ROOT:?}
[[ $root == /tmp/talk-private-bus.???????? && $XDG_RUNTIME_DIR == "$root/run" &&
   $DBUS_SESSION_BUS_ADDRESS == "unix:path=$root/run/bus"* && -z ${DISPLAY:-} && -z ${WAYLAND_DISPLAY:-} ]]
export DBUS_SYSTEM_BUS_ADDRESS="unix:path=$root/run/absent" NO_AT_BRIDGE=1 XDG_SESSION_TYPE=wayland
kwin_wayland --virtual --socket talk-test --width 1500 --height 1125 --scale 1 \
    --no-lockscreen --no-global-shortcuts >"$root/kwin.log" 2>&1 &
compositor=$!
trap 'kill "$compositor" 2>/dev/null || true; wait "$compositor" || true' EXIT
for ((i=0;i<80;i++)); do
    [[ -S $root/run/talk-test ]] && break
    kill -0 "$compositor"
    sleep .05
done
[[ -S $root/run/talk-test ]]
export WAYLAND_DISPLAY=talk-test WINIT_UNIX_BACKEND=wayland SLINT_SCALE_FACTOR=1.25
python3 tests/native/desktop_smoke.py "$2"
