#!/bin/sh
set -eu
cd "$(dirname "$0")/.."
export PATH="$HOME/.cargo/bin:$PATH"
case ${1:-} in
  check)
    "${CARGO:-cargo}" fmt --all -- --check
    "${CARGO:-cargo}" fmt --manifest-path ui/Cargo.toml -- --check
    exec "${CARGO:-cargo}" check --locked ;;
  test) shift; exec "${CARGO:-cargo}" test --locked "$@" ;;
  *)
    # The macOS Python launcher injects SDK paths, invalidating Cargo's C builds.
    # Preserve the difference between an unset variable and an empty one.
    export YR_ORIGINAL_CPATH="${CPATH+x}${CPATH-}"
    export YR_ORIGINAL_SDKROOT="${SDKROOT+x}${SDKROOT-}"
    export YR_ORIGINAL_LIBRARY_PATH="${LIBRARY_PATH+x}${LIBRARY_PATH-}"
    exec python3 -B scripts/dev_loop.py "$@" ;;
esac
