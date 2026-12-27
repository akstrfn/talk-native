# shellcheck shell=bash
# Sourced by the Linux-hosted package builders from the repository root.
# Cargo and generated code may embed source paths even in stripped builds.
export CARGO_TARGET_DIR="${CARGO_TARGET_DIR:-$PWD/target}"
[[ $CARGO_TARGET_DIR == /* ]] || { echo "CARGO_TARGET_DIR must be absolute" >&2; exit 1; }
unset TALK_BUILD_DIAGNOSTICS
if [[ -z ${TALK_BUILD_REVISION:-} ]] && git rev-parse --verify HEAD >/dev/null 2>&1; then
    TALK_BUILD_REVISION=$(git rev-parse HEAD)
    export TALK_BUILD_REVISION="${TALK_BUILD_REVISION:0:12}"
fi
# Keep the caller's flags and paths with spaces intact. The last matching
# --remap-path-prefix wins, so put the more specific paths last.
if [[ ! -v CARGO_ENCODED_RUSTFLAGS ]]; then
    read -r -a rust_flags <<<"${RUSTFLAGS:-}"
    printf -v CARGO_ENCODED_RUSTFLAGS '%s\037' "${rust_flags[@]}"
    CARGO_ENCODED_RUSTFLAGS=${CARGO_ENCODED_RUSTFLAGS%$'\037'}
fi
for mapping in "$HOME=/home/build" "$PWD=/talk-native" "${CARGO_HOME:-$HOME/.cargo}=/cargo" \
               "$CARGO_TARGET_DIR=/build"; do
    CARGO_ENCODED_RUSTFLAGS+="${CARGO_ENCODED_RUSTFLAGS:+$'\037'}--remap-path-prefix=$mapping"
done
export CARGO_ENCODED_RUSTFLAGS
