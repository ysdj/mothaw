# Sourced by dev-loop.sh for the installed macOS application.
source_root=$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd -P)
bundle_executable() {
  local name
  name=$(/usr/libexec/PlistBuddy -c 'Print :CFBundleExecutable' "$1/Contents/Info.plist") || return 1
  [[ $name =~ ^young-router(-[a-z]+)?$ ]] || return 1
  printf 'Contents/MacOS/%s\n' "$name"
}
data="$HOME/.young-router/.litellm-runtime"
stage_dir= relay_pid= channel= swapped=0

validate_app() {
  local bundle=$1 signature exe
  exe=$(bundle_executable "$bundle") || return 1
  [[ $bundle == *.app && -d $bundle && ! -L $bundle && -f $bundle/$exe && $(realpath "$bundle/$exe") == "$bundle/$exe" ]] || return 1
  [[ $(/usr/libexec/PlistBuddy -c 'Print :CFBundleIdentifier' "$bundle/Contents/Info.plist") == young.router.app ]] || return 1
  signature=$(codesign -dv --verbose=2 "$bundle" 2>&1) || return 1
  grep -Fxq 'Signature=adhoc' <<<"$signature" && grep -Fxq 'Identifier=young.router.app' <<<"$signature" || return 1
  codesign --verify "$bundle"
}
app_pids() {
  local exe
  exe=$(bundle_executable "$app") || return 1
  ps -axww -o pid=,uid=,command= | awk -v uid="$UID" -v exe="$app/$exe" '
    $2==uid {pid=$1; sub(/^[[:space:]]*[0-9]+[[:space:]]+[0-9]+[[:space:]]+/,""); if ($0==exe) print pid}'
}
owner() {
  local pid=$1 owners files exe
  exe=$(bundle_executable "$app") || return 1
  [[ $pid =~ ^[1-9][0-9]*$ && $pid -gt 1 && $(app_pids) == "$pid" ]] || return 1
  owners=$(lsof -nP -iTCP:"$port" -sTCP:LISTEN -Fp | awk '/^p/{print substr($0,2)}' | sort -u) || return 1
  [[ $owners == "$pid" ]] || return 1
  files=$(lsof -nP -p "$pid" -Fn) || return 1
  grep -Fxq "n$app/$exe" <<<"$files" && grep -Fxq "n$data/runtime-state.db" <<<"$files"
}
installed_pid() {
  local pid
  validate_app "$app" || fail "invalid or non-local signature: $app"
  pid=$(app_pids) || return 1
  owner "$pid" || fail "expected one desktop owning port $port and runtime at $app"
  echo "$pid"
}
quit_app() {
  local pid=$1 end=$((SECONDS+320)) running
  [[ $pid =~ ^[1-9][0-9]*$ && $pid -gt 1 && $(app_pids) == "$pid" ]] || return 1
  kill -TERM "$pid" || return 1
  # The gateway drains accepted HTTP bodies for up to 300 seconds.
  while kill -0 "$pid" 2>/dev/null; do
    (( SECONDS < end )) || return 1
    sleep .1
  done
  running=$(app_pids) && [[ -z $running ]]
}
close_relay() {
  if [[ $relay_pid ]]; then
    kill "$relay_pid" 2>/dev/null || :
    wait "$relay_pid" 2>/dev/null || :
    relay_pid=
  fi
  if [[ $channel && -S $channel ]]; then rm -f "$channel"; fi
  channel=
}
cleanup_stage() {
  close_relay
  if [[ $stage_dir ]]; then
    if (( swapped )); then echo "Previous bundle retained at $stage" >&2; else rm -rf "$stage_dir"; fi
  fi
}
await_relay() {
  local end=$((SECONDS+5))
  until grep -Eq "^($1)$" "$stage_dir/relay" 2>/dev/null; do
    (( SECONDS < end )) || return 1
    sleep .03
  done
}
launch() {
  local end=$((SECONDS+30))
  if [[ $relay_pid ]] && grep -qx held "$stage_dir/relay"; then
    local args=(-n --env "YOUNG_ROUTER_DEV_LISTENER_SOCKET=$channel" "$app")
    if ! timeout 15 open "${args[@]}" 2>"$stage_dir/open.log"; then
      grep -Fq 'error -600.' "$stage_dir/open.log" || { cat "$stage_dir/open.log" >&2; return 1; }
      sleep .25
      if [[ -z $(app_pids) ]]; then timeout 15 open "${args[@]}" || return 1; fi
    fi
    while kill -0 "$relay_pid" 2>/dev/null; do (( SECONDS < end )) || return 1; sleep .05; done
    wait "$relay_pid" || return 1
    relay_pid=
  else
    timeout 15 open "$app" || return 1
  fi
  while (( SECONDS < end )); do
    live=$(app_pids) || return 1
    if [[ $live && $live != "$previous" ]] && owner "$live" && probe /health/readiness; then return 0; fi
    sleep .2
  done
  return 1
}

preflight() {
  # Only the read-only config check needs desktop-managed provider bindings.
  local base=http://127.0.0.1:1/v1 exe
  exe=$(bundle_executable "$stage") || return 1
  YOUNG_ROUTER_OUR_FREE_MODEL_BASE=$base YOUNG_ROUTER_OUR_FREE_MODEL_KEY=preflight-only \
  YOUNG_ROUTER_OUR_FREE_MODEL_KILO_BASE=$base YOUNG_ROUTER_OUR_FREE_MODEL_KILO_KEY=preflight-only \
  YOUNG_ROUTER_WORKBUDDY_AI_BASE=$base YOUNG_ROUTER_WORKBUDDY_BASE=$base \
  YOUNG_ROUTER_WORKBUDDY_GLOBAL_BASE=$base YOUNG_ROUTER_WORKBUDDY_GLOBAL_KEY=preflight-only \
  YOUNG_ROUTER_WORKBUDDY_KEY=preflight-only TOKIO_WORKER_THREADS=1 timeout 30 "$stage/$exe" --config "$data/config.yaml" check
}
rollback() {
  local pid
  close_relay
  if (( swapped )); then
    pid=$(app_pids)
    if [[ $pid ]]; then quit_app "$pid" || fail 'cannot safely stop replacement'; fi
    "$helper" swap "$app" "$stage"
    swapped=0
  fi
  launch || fail 'original bundle restored but failed to launch'
  fail "update failed; original app running again as PID $live"
}
sync_installed() {
  local backup=$root/original resources tmp exe old_exe key name
  stage_dir=$(mktemp -d "${app%/*}/.young-router.XXXXXX")
  stage=$stage_dir/${app##*/}
  if [[ $action == restore ]]; then
    [[ -d $backup && ! -L $backup ]] || fail "no backup at $backup"
    cp -cR "$backup" "$stage"
    outcome=restored
  else
    cp -cR "$app" "$stage"
    resources=$stage/Contents/Resources
    old_exe=$(bundle_executable "$stage")
    exe=Contents/MacOS/young-router
    if [[ $old_exe != "$exe" ]]; then
      /usr/libexec/PlistBuddy -c "Set :CFBundleExecutable ${exe##*/}" "$stage/Contents/Info.plist"
      rm -f "$stage/$old_exe"
    fi
    for key in CFBundleDisplayName CFBundleName; do
      name=$(/usr/libexec/PlistBuddy -c "Print :$key" "$source_root/resources/macos/Info.plist")
      /usr/libexec/PlistBuddy -c "Set :$key $name" "$stage/Contents/Info.plist"
    done
    install -m 755 "$binary" "$stage/$exe"
    install -m 644 src/upstream/NOTICES.md "$resources/NOTICES.md"
    rm -f "$resources/web/bootstrap.js"
    cp ui/assets/{index.html,OFL.txt} "$resources/web/"
    if (( web )); then
      cp ui/dist/{young_router_ui.js,young_router_ui_bg.wasm.gz,NotoSansSC.ttf.gz} "$resources/web/"
      rm -f "$resources/web/young_router_ui_bg.wasm" "$resources/web/NotoSansSC.ttf"
    else
      cp ui/assets/NotoSansSC.ttf "$resources/web/"
      rm -f "$resources/web/NotoSansSC.ttf.gz"
    fi
    rm -rf "$resources"/{antigravity-bridge,workbuddy,our-free-model,dsh-vision-router}
    rm -f "$resources"/{our_free_model_worker.mjs,dsh_vision_worker.mjs} "$resources/runtime/bin"/{bun,node,NODE_LICENSE,BUN_VERSION,BUN_LICENSE}
    codesign --force --sign - "$stage"
    outcome=updated
  fi
  validate_app "$stage" || fail 'invalid staged bundle'
  preflight
  [[ $(installed_pid) == "$previous" ]] || fail 'desktop changed while building'
  if [[ $action != restore ]]; then
    if [[ ! -e $backup ]]; then
      tmp=$(mktemp -d "$root/backup.XXXXXX")
      cp -cR "$app" "$tmp/${app##*/}"
      validate_app "$tmp/${app##*/}" || fail 'invalid backup'
      mv "$tmp/${app##*/}" "$backup"
      rmdir "$tmp"
    fi
    if (( ! web )) && cmp -s "$stage/$exe" "$app/$exe"; then
      probe /health/readiness
      verify
      owner "$previous"
      live=$previous outcome="unchanged $app"
      return
    fi
    channel=$data/dev-loop-$previous.sock
    [[ ! -e $channel ]] || { channel=; fail 'restart socket already exists'; }
    "$helper" relay "$channel" "$port" "$previous" > "$stage_dir/relay" &
    relay_pid=$!
    await_relay ready || fail 'restart socket unavailable'
  fi
  quit_app "$previous" || fail 'desktop did not exit cleanly; no forced quit'
  if [[ $relay_pid ]]; then await_relay 'held|closed' || rollback; fi
  "$helper" swap "$app" "$stage" || rollback
  swapped=1
  launch && verify && owner "$live" || rollback
  swapped=0
  outcome="$outcome $app (previous PID $previous)"
}
