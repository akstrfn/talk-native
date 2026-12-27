#!/usr/bin/env bash
# Isolated headless Rust test wrapper for Linux. Runs the locked workspace test
# suite through scripts/offscreen-test.sh (disposable HOME/XDG/temp and no
# inherited D-Bus session). CARGO_HOME and RUSTUP_HOME are resolved to explicit
# absolute paths and passed across the clean environment so both rustup
# toolchains (CI) and system rustc/cargo (Arch) can reuse the existing cache.
#
# Network use is limited to the host-target locked dependency fetch below;
# tests always run with --offline. Extra arguments are forwarded to cargo test
# without eval, and a user-set positive CARGO_BUILD_JOBS crosses env -i.
set -euo pipefail

repo_root=$(CDPATH='' cd -- "$(dirname -- "$(readlink -f -- "$0")")/.." && pwd)
cd -- "$repo_root"

home_dir=${HOME:?HOME must be set to an absolute path}
cargo_home=${CARGO_HOME:-$home_dir/.cargo}
rustup_home=${RUSTUP_HOME:-$home_dir/.rustup}
for path in "$home_dir" "$cargo_home" "$rustup_home"; do
    case "$path" in
    /*) ;;
    *)
        echo "test-rust: expected an absolute path, got: $path" >&2
        exit 2
        ;;
    esac
done

build_jobs=${CARGO_BUILD_JOBS:-}
if [ -n "$build_jobs" ] && [[ ! $build_jobs =~ ^0*[1-9][0-9]*$ ]]; then
    echo "test-rust: CARGO_BUILD_JOBS must be a positive integer" >&2
    exit 2
fi

cargo_bin=$(command -v cargo) || {
    echo "test-rust: cargo is not on PATH" >&2
    exit 2
}
# Make the path absolute without resolving a rustup proxy symlink, which must
# keep its cargo argv[0] name.
cargo_bin="$(CDPATH='' cd -- "$(dirname -- "$cargo_bin")" && pwd)/$(basename -- "$cargo_bin")"
host_tuple=$(rustc --print host-tuple)

"$cargo_bin" fetch --locked --target "$host_tuple"

env_args=(CARGO_HOME="$cargo_home" RUSTUP_HOME="$rustup_home")
if [[ -n ${CARGO_TARGET_DIR:-} ]]; then
    [[ $CARGO_TARGET_DIR == /* ]] || { echo "test-rust: CARGO_TARGET_DIR must be absolute" >&2; exit 2; }
    env_args+=(CARGO_TARGET_DIR="$CARGO_TARGET_DIR")
fi
for key in TALK_GST_STATIC PKG_CONFIG_PATH CARGO_INCREMENTAL CARGO_PROFILE_DEV_DEBUG CARGO_PROFILE_TEST_DEBUG; do
    if [[ -v "$key" ]]; then
        env_args+=("$key=${!key}")
    fi
done
if [ -n "$build_jobs" ]; then
    env_args+=(CARGO_BUILD_JOBS="$build_jobs")
fi
if [ -n "${RUSTUP_TOOLCHAIN:-}" ]; then
    env_args+=(RUSTUP_TOOLCHAIN="$RUSTUP_TOOLCHAIN")
fi
exec bash "$repo_root/scripts/offscreen-test.sh" \
    env "${env_args[@]}" "$cargo_bin" test --workspace --locked --offline "$@"
