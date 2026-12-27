#!/usr/bin/env bash
# No inherited display, user settings or session/system D-Bus. The deliberately
# absent socket disables autolaunch for desktop services.
set -euo pipefail
umask 077
root=$(mktemp -d /tmp/talk-offscreen.XXXXXXXX)
trap 'rm -rf -- "$root"' EXIT
mkdir "$root"/{home,run,config,cache,data,state,tmp}
env -i PATH="$PATH" LD_LIBRARY_PATH="${LD_LIBRARY_PATH:-}" HOME="$root/home" TMPDIR="$root/tmp" LANG=C.UTF-8 \
    XDG_RUNTIME_DIR="$root/run" XDG_CONFIG_HOME="$root/config" XDG_CACHE_HOME="$root/cache" \
    XDG_DATA_HOME="$root/data" XDG_STATE_HOME="$root/state" XDG_CONFIG_DIRS="$root/config" \
    DBUS_SESSION_BUS_ADDRESS="unix:path=$root/run/no-bus" DBUS_SYSTEM_BUS_ADDRESS="unix:path=$root/run/no-bus" \
    ASAN_OPTIONS=halt_on_error=1 UBSAN_OPTIONS=halt_on_error=1:print_stacktrace=1 \
    NO_AT_BRIDGE=1 \
    "$@"
