#!/bin/bash
set -euo pipefail
cd "$(dirname "$0")/.."
export PATH="$HOME/.cargo/bin:$PATH"
for script in scripts/*.sh; do bash -n "$script"; done
scripts/dev-loop.sh test --example dev_socket
scratch=$(mktemp -d /tmp/young-router-test.XXXXXX)
trap 'rm -rf "$scratch"' EXIT

cache=$scratch/cache
mkdir -p "$cache/debug/build/demo/aaaaaaaaaaaaaaaa/out" \
  "$cache/debug/build/demo/bbbbbbbbbbbbbbbb/out" \
  "$cache/debug/build/demo/cccccccccccccccc/out" \
  "$cache/debug/incremental/demo-old-1"
printf old > "$cache/debug/build/demo/aaaaaaaaaaaaaaaa/out/old"
printf fresh > "$cache/debug/build/demo/bbbbbbbbbbbbbbbb/out/fresh"
printf old > "$cache/debug/build/demo/cccccccccccccccc/out/old"
touch -t 202001010000 "$cache/debug/build/demo/aaaaaaaaaaaaaaaa" \
  "$cache/debug/build/demo/aaaaaaaaaaaaaaaa/out" \
  "$cache/debug/build/demo/aaaaaaaaaaaaaaaa/out/old" \
  "$cache/debug/build/demo/cccccccccccccccc" \
  "$cache/debug/build/demo/cccccccccccccccc/out" \
  "$cache/debug/build/demo/cccccccccccccccc/out/old" \
  "$cache/debug/incremental/demo-old-1"
printf fresh > "$cache/debug/build/demo/cccccccccccccccc/out/fresh"
touch -t 202001010000 "$cache/debug/build/demo/cccccccccccccccc" \
  "$cache/debug/build/demo/cccccccccccccccc/out"
scripts/prune-build-cache.sh "$cache" >/dev/null
[[ ! -e $cache/debug/build/demo/aaaaaaaaaaaaaaaa ]]
[[ -e $cache/debug/build/demo/bbbbbbbbbbbbbbbb/out/fresh ]]
[[ -e $cache/debug/build/demo/cccccccccccccccc/out/fresh ]]
[[ ! -e $cache/debug/incremental/demo-old-1 ]]

export HOME=$scratch
export YOUNG_ROUTER_DEV_ROOT=$scratch/sandbox
reject() {
  if scripts/dev-loop.sh "$@" >"$scratch/output" 2>&1; then echo "unexpected success: $*" >&2; exit 1; fi
}
reject --isolated restore
reject --isolated --web
reject --isolated --probe //example.org
reject --isolated --expect-context model=0
reject --isolated --app /tmp/example.app
reject --wait
YOUNG_ROUTER_DEV_ROOT=$HOME reject --isolated stop
scripts/dev-loop.sh --isolated stop
[[ $OSTYPE == darwin* ]] || exit 0
source scripts/dev-macos.sh
fail() { echo "$*" >&2; exit 1; }
app="$scratch/Young Router.app"
root=$scratch/state
port=12390
mkdir -p "$root" "$app/Contents/MacOS" "$app/Contents/Resources/web"
cp resources/macos/Info.plist "$app/Contents/Info.plist"
exe=$(bundle_executable "$app")
[[ $exe == Contents/MacOS/young-router ]]
binary=$scratch/new
printf old > "$app/$exe"
printf new > "$binary"
ps() { printf '71 %s %s\n72 %s %s helper\n73 %s /tmp/other\n' "$UID" "$app/$exe" "$UID" "$app/$exe" "$UID"; }
lsof() {
  if [[ $3 == -p || $2 == -p ]]; then printf 'p71\nftxt\nn%s\nf9\nn%s\n' "$app/$exe" "$data/runtime-state.db"
  else printf '%s\n' "$mock_owners"; fi
}
mock_owners=$'p71\nf13'
owner 71
for mock_owners in p72 $'p71\nf13\np72'; do if owner 71; then exit 1; fi; done
# All deployment commands below operate on the disposable bundle.
previous=71 action=desktop web=0
installed_pid() { echo "${target:-71}"; }
validate_app() {
  local executable
  executable=$(bundle_executable "$1") || return 1
  [[ -f $1/$executable ]]
}
codesign() { :; }
timeout() {
  [[ $3 == --config && $5 == check && $YOUNG_ROUTER_WORKBUDDY_KEY == preflight-only ]]
  [[ ${reject_config:-0} == 0 ]]
}
probe() { :; }
verify() { [[ ${reject_probe:-0} == 0 ]]; }
owner() { [[ $1 == 71 || $1 == 82 ]]; }
quit_app() { echo "$1" >> "$scratch/stops"; }
app_pids() { echo 82; }
launch() { [[ ! ${YOUNG_ROUTER_WORKBUDDY_KEY+x} ]]; live=82; }
helper=fake_native
fake_native() {
  case $1 in
    relay) printf 'ready\nclosed\n' ;;
    swap) mv "$2" "$scratch/temp"; mv "$3" "$2"; mv "$scratch/temp" "$3" ;;
    *) exit 1 ;;
  esac
}
deploy() (set -e; trap cleanup_stage EXIT; sync_installed)
expect_failure() {
  local code
  set +e
  deploy >"$scratch/output" 2>&1
  code=$?
  set -e
  [[ $code != 0 ]]
}
unset YOUNG_ROUTER_WORKBUDDY_KEY
reject_config=1 expect_failure
target=72 expect_failure
action=restore expect_failure
[[ ! -f $scratch/stops ]]
binary="$app/$exe" deploy
[[ ! -f $scratch/stops && -d $root/original ]]
reject_probe=1 expect_failure
binary="$scratch/new"
[[ $(<"$app/$exe") == old && $(<"$scratch/stops") == $'71\n82' ]]
deploy
[[ $(<"$app/$exe") == new ]]
for key in CFBundleDisplayName CFBundleName; do
  [[ $(/usr/libexec/PlistBuddy -c "Print :$key" "$app/Contents/Info.plist") == Mothaw ]]
done
for asset in index.html NotoSansSC.ttf OFL.txt; do
  cmp "ui/assets/$asset" "$app/Contents/Resources/web/$asset"
done
# Exercise resource replacement in a disposable project, not ui/dist.
fixture=$scratch/project
mkdir -p "$fixture/ui/assets" "$fixture/ui/dist" "$fixture/src/upstream"
cp ui/assets/{index.html,OFL.txt,NotoSansSC.ttf} "$fixture/ui/assets/"
cp src/upstream/NOTICES.md "$fixture/src/upstream/NOTICES.md"
printf new-js > "$fixture/ui/dist/young_router_ui.js"
printf new-wasm | gzip -9n > "$fixture/ui/dist/young_router_ui_bg.wasm.gz"
printf new-font | gzip -9n > "$fixture/ui/dist/NotoSansSC.ttf.gz"
printf stale-wasm > "$app/Contents/Resources/web/young_router_ui_bg.wasm"
web=1
(cd "$fixture"; deploy)
for asset in young_router_ui.js young_router_ui_bg.wasm.gz NotoSansSC.ttf.gz; do
  cmp "$fixture/ui/dist/$asset" "$app/Contents/Resources/web/$asset"
done
[[ ! -e $app/Contents/Resources/web/young_router_ui_bg.wasm ]]
[[ ! -e $app/Contents/Resources/web/NotoSansSC.ttf ]]
# A subsequent native-only update keeps the packed WASM but replaces its font
# from source, without leaving a stale compressed font to shadow the update.
web=0
printf newer > "$binary"
(cd "$fixture"; deploy)
cmp "$fixture/ui/assets/NotoSansSC.ttf" "$app/Contents/Resources/web/NotoSansSC.ttf"
[[ ! -e $app/Contents/Resources/web/NotoSansSC.ttf.gz ]]
cmp "$fixture/ui/dist/young_router_ui_bg.wasm.gz" "$app/Contents/Resources/web/young_router_ui_bg.wasm.gz"
action=restore deploy
[[ $(<"$app/$exe") == old ]]
echo 'Shell deployment tests passed'
