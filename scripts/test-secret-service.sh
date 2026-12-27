#!/usr/bin/env bash
# Linux-only private Secret Service check: build the talk-desktop lib test
# binary offline and run only ignored synthetic tests on a nonactivating
# private D-Bus session through the fake service.
#
# This file also provides the shared Cargo artifact discovery helpers sourced
# by scripts/test-private-bus.sh so the JSON selector has one implementation.
set -euo pipefail

private_bus_repo_root() {
    local caller=${1:-$0}
    CDPATH='' cd -- "$(dirname -- "$(readlink -f -- "$caller")")/.." && pwd
}

resolve_python_bin() {
    local python_bin=${TALK_TEST_PYTHON:-/usr/bin/python3}
    if [ ! -x "$python_bin" ]; then
        python_bin=$(command -v python3) || return 1
    fi
    printf '%s\n' "$python_bin"
}

# Build the talk-desktop lib test binary offline and print its executable path.
# Arguments: diagnostic label, temporary file for Cargo's JSON messages, python.
build_talk_desktop_lib_test_executable() {
    local label=$1
    local artifacts=$2
    local python_bin=$3
    local cargo_args=(--lib --no-run --message-format=json)
    if [ -n "${CARGO_TARGET_DIR:-}" ]; then
        case "$CARGO_TARGET_DIR" in
        /*) cargo_args+=(--target-dir "$CARGO_TARGET_DIR") ;;
        *) echo "$label: CARGO_TARGET_DIR must be absolute" >&2; return 2 ;;
        esac
    fi
    local status=0
    bash scripts/test-rust.sh "${cargo_args[@]}" >"$artifacts" || status=$?
    if [ "$status" -ne 0 ]; then
        return "$status"
    fi
    local exe
    if ! exe=$("$python_bin" - "$artifacts" <<'PY'
import json
import sys

matches = []
with open(sys.argv[1], encoding='utf-8') as stream:
    for line in stream:
        try:
            message = json.loads(line)
        except json.JSONDecodeError:
            continue
        target = message.get('target') or {}
        profile = message.get('profile') or {}
        executable = message.get('executable')
        if (
            message.get('reason') == 'compiler-artifact'
            and executable
            and target.get('name') == 'talk_desktop'
            and 'lib' in target.get('kind', [])
            and profile.get('test') is True
        ):
            matches.append(executable)
if len(matches) != 1:
    raise SystemExit(f'expected one talk_desktop lib test executable, found {len(matches)}')
print(matches[0])
PY
    ); then
        echo "$label: failed to extract talk-desktop test executable" >&2
        return 1
    fi
    if [ ! -x "$exe" ]; then
        echo "$label: test executable is not executable: $exe" >&2
        return 1
    fi
    printf '%s\n' "$exe"
}

if [[ ${BASH_SOURCE[0]} == "$0" ]]; then
    if [ "$#" -ne 0 ]; then
        echo "usage: test-secret-service.sh" >&2
        exit 2
    fi
    [ "$(uname -s)" = Linux ] || { echo "test-secret-service: Linux-only check" >&2; exit 2; }
    repo_root=$(private_bus_repo_root "$0")
    cd -- "$repo_root"
    export CARGO_NET_OFFLINE=true

    python_bin=$(resolve_python_bin) || {
        echo "test-secret-service: /usr/bin/python3 is unavailable" >&2
        exit 2
    }
    artifacts=$(mktemp)
    trap 'rm -f -- "$artifacts"' EXIT
    exe=$(build_talk_desktop_lib_test_executable "test-secret-service" "$artifacts" "$python_bin")

    if ! output=$(bash scripts/offscreen-test.sh bash scripts/private-dbus-test.sh \
        "$python_bin" tests/native/fake_secret_service.py \
        "$exe" linux::secret_tests --ignored 2>&1); then
        printf '%s\n' "$output" >&2
        echo "test-secret-service: private Secret Service tests failed" >&2
        exit 1
    fi
    printf '%s\n' "$output"

    required=(
        secret_service_metadata_migration_prompt_malformed_and_invalid_cases
        kwallet_plain_sessions_add_second_account_and_switch_back
    )
    for name in "${required[@]}"; do
        grep -Eq "test linux::secret_tests::${name} \.\.\. ok" <<<"$output" || {
            echo "test-secret-service: required test did not run and pass: $name" >&2
            exit 1
        }
    done
    grep -Eq 'test result: ok\.[[:space:]]+[1-9][0-9]* passed' <<<"$output" || {
        echo "test-secret-service: no passing ignored tests were reported" >&2
        exit 1
    }
    echo "test-secret-service: required migration and KWallet tests passed"
fi
