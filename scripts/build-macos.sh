#!/bin/sh
set -eu
cd "$(dirname "$0")/.."
app=target/YoungRouter.app
"${CARGO:-${HOME}/.cargo/bin/cargo}" run --quiet --locked --manifest-path src/upstream/check/Cargo.toml --target-dir target/upstream-check
export YOUNG_ROUTER_UPSTREAMS_CHECKED=1
sh scripts/build-web.sh
"${CARGO:-${HOME}/.cargo/bin/cargo}" build --locked --release --features desktop
rm -rf "$app/Contents/MacOS"
mkdir -p "$app/Contents/MacOS" "$app/Contents/Resources/web"
install -m 644 resources/macos/Info.plist "$app/Contents/Info.plist"
install -m 755 "${CARGO_TARGET_DIR:-target}/release/young-router" "$app/Contents/MacOS/young-router"
install -m 644 ui/assets/AppIcon.icns "$app/Contents/Resources/AppIcon.icns"
package_version=$(awk '/^\[package\]$/ { package = 1; next } /^\[/ { package = 0 } package && /^version[[:space:]]*=/ { gsub(/"/, "", $3); print $3; exit }' Cargo.toml)
build_number=${YOUNG_ROUTER_BUILD_NUMBER:-0}
case "$build_number" in
  ''|*[!0-9]*) echo "YOUNG_ROUTER_BUILD_NUMBER must be an unsigned integer" >&2; exit 1 ;;
esac
release_channel=${YOUNG_ROUTER_RELEASE_CHANNEL:-dev}
case "$release_channel" in
  ''|*[!A-Za-z0-9._-]*) echo "YOUNG_ROUTER_RELEASE_CHANNEL must be a simple channel name" >&2; exit 1 ;;
esac
/usr/libexec/PlistBuddy -c "Set :CFBundleShortVersionString $package_version" "$app/Contents/Info.plist"
/usr/libexec/PlistBuddy -c "Set :CFBundleVersion $build_number" "$app/Contents/Info.plist"
/usr/libexec/PlistBuddy -c "Delete :YoungRouterReleaseChannel" "$app/Contents/Info.plist" >/dev/null 2>&1 || true
/usr/libexec/PlistBuddy -c "Add :YoungRouterReleaseChannel string $release_channel" "$app/Contents/Info.plist"
rm -f "$app/Contents/Resources/web/bootstrap.js" "$app/Contents/Resources/web/young_router_ui_bg.wasm" "$app/Contents/Resources/web/NotoSansSC.ttf"
cp ui/dist/index.html ui/dist/young_router_ui.js ui/dist/young_router_ui_bg.wasm.gz ui/dist/NotoSansSC.ttf.gz ui/dist/OFL.txt "$app/Contents/Resources/web/"
resources="$app/Contents/Resources"
install -m 644 src/upstream/NOTICES.md "$resources/NOTICES.md"
rm -f "$resources/runtime/bin/BUN_VERSION" "$resources/runtime/bin/BUN_LICENSE"
rm -f "$resources/dsh_vision_worker.mjs" "$resources/our_free_model_worker.mjs" "$resources/runtime/bin/bun" "$resources/runtime/bin/node" "$resources/runtime/bin/NODE_LICENSE"
rm -rf "$resources/antigravity-bridge" "$resources/dsh-vision-router" "$resources/our-free-model" "$resources/workbuddy"
codesign --force --sign - "$app"
