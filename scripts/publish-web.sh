#!/usr/bin/env bash
# Publish only the public Web build and its licenses.
set -euo pipefail
dir=${1:?usage: publish-web.sh WEB_ASSET_DIRECTORY}
revision=$(git rev-parse HEAD)
tag=refs/tags/web-$revision
assets=(young_router_ui.js young_router_ui_bg.wasm.gz NotoSansSC.ttf.gz)
work=$(mktemp -d)
candidate=
cleanup() {
  if [[ -n $candidate ]]; then
    git push origin ":$candidate" || echo "Could not remove $candidate" >&2
  fi
  rm -rf "$work"
}
trap cleanup EXIT

refs=$(git ls-remote --refs origin 'refs/tags/web-*' 'refs/tags/cdn-check-*')
commit=
updates=()
retired=()
while read -r id ref; do
  if [[ $ref == "$tag" ]]; then
    commit=$id
  elif [[ $ref =~ ^refs/tags/(web|cdn-check)-[0-9a-f]{40}$ ]]; then
    updates+=(":$ref")
    retired+=("$id")
  fi
done <<< "$refs"

if [[ -z $commit ]]; then
  gzip -t "$dir/young_router_ui_bg.wasm.gz" "$dir/NotoSansSC.ttf.gz"
  # A parentless commit keeps source and earlier bundles out of the CDN tree.
  commit=$(
    export GIT_INDEX_FILE="$work/index"
    git add -- LICENSE
    git --work-tree="$dir" add -f -- OFL.txt "${assets[@]}"
    git -c user.name='github-actions[bot]' -c user.email='41898282+github-actions[bot]@users.noreply.github.com' \
      commit-tree "$(git write-tree)" -m "Young Router Web $revision"
  )
  git push origin "$commit:refs/tags/cdn-check-$commit"
  candidate=refs/tags/cdn-check-$commit
  updates+=("$commit:$tag" ":$candidate")
fi

for asset in "${assets[@]}"; do
  curl -fsSL --connect-timeout 15 --max-time 120 --retry 3 --retry-all-errors \
    "https://cdn.jsdelivr.net/gh/ysdj/young-router@$commit/$asset" -o "$work/download"
  cmp "$dir/$asset" "$work/download"
done

# Never let a slow build retire the tags of a newer push.
main=$(git ls-remote --exit-code origin refs/heads/main)
[[ ${main%%$'\t'*} == "$revision" ]] || { echo 'Superseded by a new main'; exit 1; }
if ((${#updates[@]})); then
  git push --atomic origin "${updates[@]}"
  candidate=
fi
echo "Published jsDelivr $commit for $revision"

# The browser requests commit URLs, not the web-* tag URLs.
if ((${#retired[@]} == 0)); then exit 0; fi
for old in "${retired[@]}"; do
  [[ $old != "$commit" ]] || continue
  for asset in "${assets[@]}"; do
    if ! curl -fsS --connect-timeout 10 --max-time 25 --retry 2 \
      "https://purge.jsdelivr.net/gh/ysdj/young-router@$old/$asset" |
      jq -e '.status == "finished" and all(.paths[]; .throttled == false and all(.providers[]; . == true))' >/dev/null; then
      echo "Warning: CDN purge incomplete for $old/$asset" >&2
    fi
  done
done
