#!/bin/bash
set -euo pipefail
cd "$(dirname "$0")/.."
export PATH="$HOME/.cargo/bin:$PATH"
cargo=${CARGO:-cargo}
case ${1:-} in
  check)
    "$cargo" fmt --all -- --check
    "$cargo" fmt --manifest-path ui/Cargo.toml -- --check
    exec "$cargo" check --locked ;;
  test) shift; exec "$cargo" test --locked "$@" ;;
esac

fail() { echo "$*" >&2; exit 1; }
usage() {
  echo 'scripts/dev-loop.sh [desktop|serve|prepare|status|restore|stop] [--isolated] [--wait] [--desktop] [--web] [--app PATH] [--probe PATH] [--expect-context MODEL=TOKENS]'
  echo 'scripts/dev-loop.sh check | test [CARGO TEST OPTIONS]'
}

action= app= context= probe_path=/v1/models
isolated=0 sync=0 desktop=0 web=0
while (( $# )); do
  case $1 in
    check|test) fail 'check and test must be first' ;;
    prepare|serve|desktop|status|stop|restore) [[ -z $action ]] || fail 'multiple actions'; action=$1 ;;
    --isolated) isolated=1 ;;
    --wait) sync=1 ;;
    --desktop) desktop=1 ;;
    --web) web=1 ;;
    --app) app=${2:?expected app path}; shift ;;
    --probe) probe_path=${2:?expected path}; shift ;;
    --expect-context) context=${2:?expected MODEL=TOKENS}; shift ;;
    -h|--help) usage; exit 0 ;;
    *) usage >&2; exit 2 ;;
  esac
  shift
done
umask 077
if (( isolated )); then
  action=${action:-serve}
  [[ -z $app && $action != restore && $web == 0 ]] || fail 'app, restore and web target the installed desktop'
  root=${YOUNG_ROUTER_DEV_ROOT:-${TMPDIR:-/tmp}/young-router-dev-$UID}
  mkdir -p "$root"
  root=$(cd "$root" && pwd -P)
  home=$(cd "$HOME" && pwd -P)
  [[ $root != "$home" && $root != "$home/.young-router" && $root != "$home/.young-router/"* && $root != / ]] || fail 'refusing a live home'
  port=${YOUNG_ROUTER_DEV_PORT:-12490}
else
  action=${action:-desktop}
  [[ $action != serve && $action != stop ]] || fail 'serve and stop require --isolated'
  [[ ! ${YOUNG_ROUTER_DEV_ROOT+x} && ! ${YOUNG_ROUTER_DEV_PORT+x} ]] || fail 'scratch settings require --isolated'
  [[ $OSTYPE == darwin* || $action == prepare ]] || fail 'installed sync requires macOS'
  app=${app:-/Applications/Young Router.app}
  app=$(cd "$(dirname "$app")" && pwd -P)/$(basename "$app")
  root="$HOME/Library/Application Support/Young Router/dev-loop${app%.app}.local"
  port=${YOUNG_ROUTER_APP_PORT:-12390}
  mkdir -p "$root"
  source scripts/dev-macos.sh
fi
[[ $port =~ ^[1-9][0-9]{0,4}$ && $port -le 65535 ]] || fail 'invalid port'
[[ $desktop == 0 || $action == prepare ]] || fail '--desktop requires prepare'
[[ $web == 0 || $action == desktop ]] || fail '--web requires desktop'
[[ $probe_path == /* && $probe_path != //* ]] || fail 'expected local probe path'
if [[ $context ]]; then
  [[ $action == serve || $action == desktop ]] && [[ $context =~ ^(.+)=([1-9][0-9]*)$ ]] || fail 'expected MODEL=TOKENS in running mode'
  model=${BASH_REMATCH[1]} tokens=${BASH_REMATCH[2]}
fi
base=http://127.0.0.1:$port
runtime=$root/home
client=$root/client-home
config=$root/config.yaml
pidfile=$root/gateway.pid
result=$root/result

probe() {
  local status
  status=$(curl --noproxy '*' -sS --max-time 10 -o "$response" -w '%{http_code}' "$base$1") || return 1
  [[ $status == 200 ]] || { echo "GET ${1%%\?*} returned $status" >&2; return 1; }
  case $1 in
    /health/readiness) jq -e '.status == "healthy"' "$response" >/dev/null ;;
    /v1/models) jq -e '.data|type == "array"' "$response" >/dev/null ;;
  esac
}
verify() {
  local path facts canonical= field=id array=data
  if [[ $probe_path != /v1/models ]]; then probe "$probe_path" || return 1; fi
  if [[ ! $context ]]; then probe /v1/models; return; fi
  for path in /v1/models '/v1/models?client_version=0.180.0' '/models?client_version=0.180.0' /codex/models; do
    probe "$path" || return 1
    facts=$(jq -ce --arg model "$model" --arg field "$field" --arg array "$array" --argjson n "$tokens" '
      [.[$array][] | select(.[$field]==$model)] | select(length==1) | .[0] |
      [.context_window,.max_context_window,.effective_context_window_percent] |
      select(all(.[]; type=="number" and floor==.) and .[0]==$n and .[1]>=$n and .[2]>0 and .[2]<=100)' "$response") || return 1
    [[ ! $canonical || $canonical == "$facts" ]] || return 1
    canonical=$facts field=slug array=models
  done
  details=" $model context/max/effective=$canonical"
}
current() {
  local pid cmd
  if (( ! isolated )); then installed_pid; return; fi
  [[ -f $pidfile ]] || return 1
  pid=$(<"$pidfile")
  [[ $pid =~ ^[1-9][0-9]*$ && $pid -gt 1 ]] || return 1
  cmd=$(ps -ww -p "$pid" -o command=) || return 1
  [[ $cmd == *"/young-router --runtime-root $runtime --client-home $client --config $config "* ]] || return 1
  echo "$pid"
}
stop_gateway() {
  local pid end
  if pid=$(current); then
    kill -TERM "$pid"
    end=$((SECONDS+5))
    while kill -0 "$pid" 2>/dev/null; do
      (( SECONDS < end )) || fail "PID $pid did not stop"
      sleep .01
    done
  fi
  rm -f "$pidfile"
}
start_gateway() {
  mkdir -p "$runtime" "$client"
  [[ -f $config ]] || cp config.example.yaml "$config"
  local env_args=(env -i PATH="$PATH" HOME="$client" YOUNG_ROUTER_HOME="$runtime" LITELLM_CONFIG_FILE="$config"
    LITELLM_RUNTIME_ROOT="$runtime" LITELLM_PORT="$port" YOUNG_ROUTER_DISABLE_MODEL_CONTEXT_REFRESH=1)
  local cmd=("$binary" --runtime-root "$runtime" --client-home "$client" --config "$config" --address 127.0.0.1 --port "$port")
  "${env_args[@]}" TOKIO_WORKER_THREADS=1 "${cmd[@]}" check
  stop_gateway
  "${env_args[@]}" "$helper" listen "$port" "${cmd[@]}" "$action" 9>&- </dev/null >"$root/gateway.log" 2>&1 &
  live=$!
  echo "$live" > "$pidfile"
  local end=$((SECONDS+30))
  until probe /health/readiness 2>/dev/null; do
    kill -0 "$live" 2>/dev/null && (( SECONDS < end )) || fail "gateway failed; see $root/gateway.log"
    sleep .01
  done
  verify && [[ $(current) == "$live" ]] || fail 'gateway verification failed'
  outcome=$action
}

build() {
  local args=() artifacts check_pid
  if [[ $action != restore ]]; then
    # Check before preparing the next bundle so a failed upstream lookup does
    # not alter the installed app. Cargo's build.rs repeats this for direct
    # builds and cached builds; the checker only writes when upstream changes.
    "$cargo" run --locked --quiet --manifest-path src/upstream/check/Cargo.toml --target-dir target/upstream-check &
    check_pid=$!
    if (( ! isolated )) && [[ $action == desktop ]]; then
      previous=$(installed_pid) || { wait "$check_pid"; return 1; }
    fi
    wait "$check_pid"
    if (( web )); then sh scripts/build-web.sh; fi
    args+=(--bin young-router)
    if (( ! isolated || desktop )) || [[ $action == desktop ]]; then args+=(--features desktop); fi
  fi
  if [[ $action != prepare ]]; then args+=(--example dev_socket); fi
  artifacts=$("$cargo" build --locked "${args[@]}" --message-format=json-render-diagnostics |
    jq -r 'select(.reason=="compiler-artifact" and .executable) | [.target.name,.executable] | @tsv')
  binary=$(awk -F '\t' '$1=="young-router" {print $2}' <<<"$artifacts")
  [[ $action == restore || -x $binary ]] || fail 'missing Cargo executable'
  if [[ $action != prepare ]]; then
    helper=$(awk -F '	' '$1=="dev_socket" {print $2}' <<<"$artifacts")
    [[ -x $helper ]] || fail 'missing listener helper'
  fi
}

response=$(mktemp "$root/response.XXXXXX")
trap 'rm -f "$response"' EXIT
if [[ $action == status ]]; then
  state='no previous run'
  if [[ -f $result ]]; then state=$(<"$result"); fi
  echo "$state"
  pid=$(current) || fail offline
  echo "running PID $pid"
  [[ $state == "ready $base PID $pid "* ]] && probe /health/readiness || exit 1
  exit 0
fi

finish() {
  local code=$?
  trap - EXIT
  set +e
  if (( ! isolated )); then cleanup_stage; elif (( code )) && [[ $live ]]; then
    kill -TERM "$live" 2>/dev/null
    rm -f "$pidfile"
  fi
  rm -f "$response"
  if (( code )); then message="failed: $action (see $root/build.log)"; fi
  echo "$message (${SECONDS}s)" | tee "$result"
  exit "$code"
}
run() {
  SECONDS=0
  live= details= outcome= message=
  trap finish EXIT
  if [[ $action == stop ]]; then stop_gateway; message=stopped; return; fi
  if [[ $action == restore ]]; then previous=$(installed_pid); fi
  build
  if [[ $action == prepare ]]; then message='built (running instance unchanged)'; return; fi
  if (( isolated )); then start_gateway; else sync_installed; fi
  message="ready $base PID $live $outcome GET ${probe_path%%\?*} OK$details"
}
background=0
if (( ! sync )) && [[ $action != stop && $action != restore ]]; then background=1; fi
exec 9>>"$root/lock"
if [[ $OSTYPE == darwin* ]]; then
  if (( background )); then lockf -t 0 9 || fail 'dev loop busy; use --wait'; else lockf 9; fi
else
  if (( background )); then flock -n 9 || fail 'dev loop busy; use --wait'; else flock 9; fi
fi
echo "working on $action" > "$result"
if (( background )); then
  trap - EXIT
  trap '' HUP
  set -m
  (set +m; run) </dev/null >"$root/build.log" 2>&1 &
  disown "$!"
  echo "queued $action (see $root/build.log)"
else
  exec > >(tee "$root/build.log") 2>&1
  run
  exit 0
fi
