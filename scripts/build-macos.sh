#!/bin/sh
set -eu
cd "$(dirname "$0")/.."
app=YoungRouter.app
sh scripts/build-web.sh
"${CARGO:-${HOME}/.cargo/bin/cargo}" build --locked --release --features desktop
mkdir -p "$app/Contents/MacOS" "$app/Contents/Resources/web"
install -m 755 "${CARGO_TARGET_DIR:-target}/release/young-router-rust" "$app/Contents/MacOS/young-router-rust"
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
cp ui/dist/index.html ui/dist/bootstrap.js ui/dist/OFL.txt ui/dist/young_router_ui.js ui/dist/young_router_ui_bg.wasm "$app/Contents/Resources/web/"
mkdir -p "$app/Contents/Resources/workbuddy"
cp src/workbuddy/worker.mjs src/workbuddy/stream.mjs src/workbuddy/credits.mjs "$app/Contents/Resources/workbuddy/"
workbuddy_dir=${YOUNG_ROUTER_WORKBUDDY_DIR:-workbuddy/connect-workbuddy}
if [ -d "$workbuddy_dir" ]; then
  cp -R "$workbuddy_dir" "$app/Contents/Resources/workbuddy/"
fi
if [ -n "${YOUNG_ROUTER_WORKBUDDY_NODE:-}" ]; then
  mkdir -p "$app/Contents/Resources/runtime/bin"
  install -m 755 "$YOUNG_ROUTER_WORKBUDDY_NODE" "$app/Contents/Resources/runtime/bin/node"
fi
mkdir -p "$app/Contents/Resources/our-free-model"
install -m 755 src/our_free_model_worker.mjs "$app/Contents/Resources/our_free_model_worker.mjs"
if [ -n "${YOUNG_ROUTER_OUR_FREE_MODEL_DIR:-}" ] && [ -f "${YOUNG_ROUTER_OUR_FREE_MODEL_DIR}/package.json" ]; then
  rsync -a --delete \
    --exclude '.git/' \
    --exclude '.github/' \
    --exclude 'test-fixtures/' \
    "${YOUNG_ROUTER_OUR_FREE_MODEL_DIR}/" "$app/Contents/Resources/our-free-model/"
fi
bridge="$app/Contents/Resources/antigravity-bridge"
mkdir -p "$bridge/dist" "$bridge/scripts"
for source in resources/antigravity-bridge-src/*.js; do
  name=$(basename "$source")
  if [ "$name" = service.js ]; then
    name=standaloneService.js
  fi
  cp "$source" "$bridge/dist/$name"
done
cp resources/antigravity-bridge-src/desktop-service.mjs "$bridge/scripts/desktop-service.mjs"
cp resources/antigravity-bridge-src/package.json "$bridge/package.json"
install -m 644 src/dsh_vision_worker.mjs "$app/Contents/Resources/dsh_vision_worker.mjs"
if [ -n "${YOUNG_ROUTER_DSH_VISION_ROUTER_DIR:-}" ] && [ -f "${YOUNG_ROUTER_DSH_VISION_ROUTER_DIR}/lib/core-primitives.js" ]; then
  mkdir -p "$app/Contents/Resources/dsh-vision-router"
  cp -R "${YOUNG_ROUTER_DSH_VISION_ROUTER_DIR}/." "$app/Contents/Resources/dsh-vision-router/"
fi
resources="$app/Contents/Resources"
mkdir -p "$resources/runtime/bin"
if [ ! -x "$resources/runtime/bin/node" ]; then
  install -m 755 "$(command -v node)" "$resources/runtime/bin/node"
fi
if [ ! -x "$resources/runtime/bin/bun" ]; then
  python3 scripts/update_bun_runtime.py --output "$resources/runtime/bin"
fi
if [ ! -f "$resources/workbuddy/connect-workbuddy/package.json" ]; then
  python3 scripts/update_connect_workbuddy.py --output "$resources/workbuddy/connect-workbuddy"
fi
if [ ! -f "$resources/our-free-model/package.json" ]; then
  python3 scripts/update_our_free_model.py --output "$resources/our-free-model"
fi
if [ ! -f "$resources/dsh-vision-router/lib/core-primitives.js" ]; then
  python3 scripts/update_dsh_vision_router.py --output "$resources/dsh-vision-router"
fi
codesign --force --sign - "$app"
