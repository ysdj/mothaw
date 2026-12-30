#!/bin/sh
set -eu
cd "$(dirname "$0")/.."
if [ -z "${YOUNG_ROUTER_UPSTREAMS_CHECKED:-}" ]; then
  "${CARGO:-cargo}" run --quiet --locked --manifest-path src/upstream/check/Cargo.toml --target-dir target/upstream-check
  export YOUNG_ROUTER_UPSTREAMS_CHECKED=1
fi

"${CARGO:-cargo}" build --manifest-path ui/Cargo.toml --locked --release --target wasm32-unknown-unknown
mkdir -p ui/dist
rm -f ui/dist/bootstrap.js
"${WASM_BINDGEN:-wasm-bindgen}" "${CARGO_TARGET_DIR:-ui/target}/wasm32-unknown-unknown/release/young_router_ui.wasm" \
    --target web --no-typescript --out-name young_router_ui --out-dir ui/dist --remove-name-section
cp ui/assets/index.html ui/assets/NotoSansSC.ttf ui/assets/OFL.txt ui/dist/
gzip -9n -c ui/dist/young_router_ui_bg.wasm > ui/dist/young_router_ui_bg.wasm.gz
gzip -9n -c ui/dist/NotoSansSC.ttf > ui/dist/NotoSansSC.ttf.gz
