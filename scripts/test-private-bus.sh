#!/usr/bin/env bash
# Linux-only private D-Bus check: build the talk-desktop lib test binary
# offline and run each ignored synthetic test on its own fresh,
# nonactivating private D-Bus session. Run via: bash scripts/test-private-bus.sh
set -euo pipefail

if [ "$#" -ne 0 ]; then
    echo "usage: bash scripts/test-private-bus.sh" >&2
    exit 2
fi
[ "$(uname -s)" = Linux ] || { echo "test-private-bus: Linux-only check" >&2; exit 2; }

script_dir=$(CDPATH='' cd -- "$(dirname -- "$(readlink -f -- "$0")")" && pwd)
# shellcheck source=test-secret-service.sh disable=SC1091
source "$script_dir/test-secret-service.sh"

repo_root=$(private_bus_repo_root "$0")
cd -- "$repo_root"
export CARGO_NET_OFFLINE=true

python_bin=$(resolve_python_bin) || {
    echo "test-private-bus: /usr/bin/python3 is unavailable" >&2
    exit 2
}
artifacts=$(mktemp)
trap 'rm -f -- "$artifacts"' EXIT
exe=$(build_talk_desktop_lib_test_executable "test-private-bus" "$artifacts" "$python_bin")

required=(
    linux::tray::tests::one_shot_evidence_bare_path_host_and_wrong_path
    linux::tray::tests::item_identity_rejects_empty_and_wrong_type_id
    linux::tray::tests::monitor_coalesces_burst_and_rejects_stale_snapshot
    linux::tray::tests::monitor_host_removal_and_recovery
    linux::tray::tests::monitor_owner_loss_and_recovery
    linux::tray::tests::monitor_owner_replacement_revalidates_and_recovers
    linux::tray::tests::monitor_signal_flood_fails_closed_under_bound
    linux::tray::tests::malformed_oversize_timeout_and_item_cap_fail_closed
    linux::tray::tests::monitor_drop_cancels_and_closes_connection
    linux::tray::tests::foreign_process_pid_and_textual_pid_are_rejected
    linux::services::cast_tests::screen_portal_returns_one_granted_node_and_fd
    linux::services::notification_tests::only_markup_aware_bodies_are_escaped
)

for test_name in "${required[@]}"; do
    if ! output=$(bash scripts/offscreen-test.sh bash scripts/private-dbus-test.sh \
        "$exe" --exact "$test_name" --ignored 2>&1); then
        printf '%s\n' "$output" >&2
        echo "test-private-bus: private bus test failed: $test_name" >&2
        exit 1
    fi
    printf '%s\n' "$output"
    grep -Eq "test ${test_name} \.\.\. ok" <<<"$output" || {
        echo "test-private-bus: required test did not run and pass: $test_name" >&2
        exit 1
    }
    grep -Eq 'test result: ok\. 1 passed; 0 failed; 0 ignored;' <<<"$output" || {
        echo "test-private-bus: expected exactly one passing test: $test_name" >&2
        exit 1
    }
done
echo "test-private-bus: required private bus tests passed"
