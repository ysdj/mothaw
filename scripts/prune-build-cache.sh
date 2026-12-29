#!/bin/bash
# Cargo names each unit's output directory after a hash of its metadata. When
# that hash changes, old unit directories stay behind indefinitely. Prune unit
# directories only when none of their contents changed recently; a file written
# by the current build marks its directory as live.
set -euo pipefail

age=${YOUNG_ROUTER_BUILD_CACHE_AGE_MINUTES:-120}
[[ $age =~ ^[1-9][0-9]*$ ]] || {
  echo 'YOUNG_ROUTER_BUILD_CACHE_AGE_MINUTES must be a positive integer' >&2
  exit 2
}

if (( $# == 0 )); then
  cd "$(dirname "$0")/.."
  set -- target ui/target
fi

removed=0 freed=0
for root in "$@"; do
  [[ -d $root ]] || continue
  while IFS= read -r -d '' unit; do
    [[ -d $unit && ! -L $unit ]] || continue
    marker=$(find "$unit" -maxdepth 3 -name invoked.timestamp -print -quit 2>/dev/null)
    if [[ -n $marker ]]; then
      [[ -n $(find "$marker" -mmin "-$age" -print -quit 2>/dev/null) ]] && continue
    elif [[ -n $(find "$unit" -mmin "-$age" -print -quit 2>/dev/null) ]]; then
      continue
    fi
    kib=$(du -sk "$unit" 2>/dev/null | awk '{print $1}')
    if rm -rf -- "$unit"; then
      removed=$((removed + 1))
      freed=$((freed + kib))
    fi
  done < <(find "$root" -type d \( -path '*/build/*/*' -o -path '*/incremental/*' \) -prune -print0 2>/dev/null)
done

(( removed == 0 )) || printf 'build-cache: removed %d stale directories (%d MiB)\n' "$removed" "$((freed / 1024))"
