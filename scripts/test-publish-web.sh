#!/usr/bin/env bash
set -euo pipefail
script=$(cd "$(dirname "$0")" && pwd)/publish-web.sh
root=$(mktemp -d)
trap 'rm -rf "$root"' EXIT
export GIT_AUTHOR_NAME=test GIT_AUTHOR_EMAIL=test@example.test
export GIT_COMMITTER_NAME=test GIT_COMMITTER_EMAIL=test@example.test
export REMOTE="$root/assets.git"
git init -q -b main "$root/source"
cd "$root/source"
echo license > LICENSE
echo private > source-only
git add .
git commit -qm source
git clone -q --bare . "$REMOTE"
git remote add origin "$REMOTE"
old=web-$(git rev-parse HEAD)
git --git-dir="$REMOTE" tag "$old"
git --git-dir="$REMOTE" tag keep
git commit --allow-empty -qm update
tag=web-$(git rev-parse HEAD)
web="$root/web"
mkdir "$web"
echo font-license > "$web/OFL.txt"
echo test > "$web/young_router_ui.js"
echo font | gzip > "$web/NotoSansSC.ttf.gz"
echo wasm | gzip > "$web/young_router_ui_bg.wasm.gz"

curl() {
  local ref arg
  for arg in "$@"; do
    if [[ $arg == https://purge.jsdelivr.net/* ]]; then
      echo '{"status":"finished","paths":[]}'
      return
    fi
    if [[ $arg == https://cdn.jsdelivr.net/* ]]; then ref=${arg#*@}; fi
  done
  git --git-dir="$REMOTE" show "${ref%%/*}:${ref#*/}" > "${!#}"
  if [[ ${ref#*/} == "${CORRUPT:-}" ]]; then echo bad >> "${!#}"; fi
}
export -f curl
tags() { git --git-dir="$REMOTE" tag --list; }
if bash "$script" "$web"; then exit 1; fi
[[ $(tags) == $'keep\n'"$old" ]]
git push -q origin main
if CORRUPT=NotoSansSC.ttf.gz bash "$script" "$web"; then exit 1; fi
[[ $(tags) == $'keep\n'"$old" ]]
git --git-dir="$REMOTE" tag "cdn-check-$(git rev-parse HEAD)"
bash "$script" "$web"
[[ $(tags) == $'keep\n'"$tag" ]]
active=$(git --git-dir="$REMOTE" rev-parse "$tag")
[[ $(git --git-dir="$REMOTE" ls-tree --name-only "$tag") == \
  $'LICENSE\nNotoSansSC.ttf.gz\nOFL.txt\nyoung_router_ui.js\nyoung_router_ui_bg.wasm.gz' ]]
bash "$script" "$web"
[[ $(git --git-dir="$REMOTE" rev-parse "$tag") == "$active" ]]
git diff --exit-code --cached
