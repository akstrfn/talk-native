#!/usr/bin/env bash
# Headless fake-service tests only. No desktop, inherited session or service activation.
set -euo pipefail
umask 077
root=$(mktemp -d /tmp/talk-private-bus.XXXXXXXX)
trap 'rm -rf -- "$root"' EXIT
mkdir "$root"/{home,run,config,cache,data,state,tmp}
cat >"$root/session.conf" <<EOF
<busconfig>
  <type>session</type><listen>unix:path=$root/run/bus</listen><auth>EXTERNAL</auth>
  <policy context="default">
    <allow send_destination="*"/><allow receive_sender="*"/><allow own="*"/>
  </policy>
</busconfig>
EOF
env -i PATH="$PATH" HOME="$root/home" TMPDIR="$root/tmp" LANG=C.UTF-8 \
    XDG_RUNTIME_DIR="$root/run" XDG_CONFIG_HOME="$root/config" XDG_CACHE_HOME="$root/cache" \
    XDG_DATA_HOME="$root/data" XDG_STATE_HOME="$root/state" TALK_TEST_ROOT="$root" \
    timeout --kill-after=2 15 dbus-run-session --config-file "$root/session.conf" -- "$@"
