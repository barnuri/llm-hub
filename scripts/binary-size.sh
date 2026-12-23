#!/bin/sh
# Compares a release binary with the same platform's asset in the latest GitHub release.
# Usage: scripts/binary-size.sh [BINARY]. Exits 1 when it grew more than MAX_GROWTH_PCT (default 2), 2 with no valid baseline.
set -eu

binary="${1:-target/release/llm-hub}"
repo="${GITHUB_REPOSITORY:-barnuri/llm-hub}"
max_growth_pct="${MAX_GROWTH_PCT:-2}"

case "$(uname -s)-$(uname -m)" in
  Linux-x86_64) asset=llm-hub-linux-x86_64 ;;
  Linux-aarch64 | Linux-arm64) asset=llm-hub-linux-aarch64 ;;
  Darwin-arm64) asset=llm-hub-macos-aarch64 ;;
  Darwin-x86_64) asset=llm-hub-macos-x86_64 ;;
  *) asset=llm-hub-windows-x86_64.exe ;;
esac

size=$(wc -c <"$binary" | tr -d ' ')
api="https://api.github.com/repos/$repo/releases"
fetch() {
  curl -fsSL ${GITHUB_TOKEN:+-H "Authorization: Bearer $GITHUB_TOKEN"} "$1"
}
# Picks "tag size" of the first stable release with a complete, non-empty exact asset.
# Reads one release object (latest) or an array (list, newest first).
pick='[ (if type == "array" then .[] else . end)
  | select((.draft // false) == false and (.prerelease // false) == false)
  | . as $r | $r.assets[]?
  | select(.name == $asset and (.state // "uploaded") == "uploaded" and ((.size // 0) | type == "number") and .size > 0)
  | "\($r.tag_name) \(.size)" ] | first // empty'
found=""
# Fast path: the latest release.
if release=$(fetch "$api/latest"); then
  found=$(printf '%s' "$release" | jq -r --arg asset "$asset" "$pick") || found=""
fi
# Fallback: newest stable release that has the asset.
if [ -z "$found" ]; then
  if releases=$(fetch "$api?per_page=100"); then
    found=$(printf '%s' "$releases" | jq -r --arg asset "$asset" "$pick") || found=""
  fi
fi
if [ -z "$found" ]; then
  echo "binary size: $size bytes. No stable release has a complete $asset asset to compare with." >&2
  exit 2
fi
tag=${found% *}
base=${found##* }

awk -v size="$size" -v base="$base" -v tag="$tag" -v asset="$asset" -v max="$max_growth_pct" 'BEGIN {
  change = size - base
  pct = change * 100 / base
  printf "| Binary | Size |\n|---|---|\n"
  printf "| %s in %s | %.2f MiB |\n", asset, tag, base / 1048576
  printf "| this build | %.2f MiB |\n\n", size / 1048576
  printf "Change: %+.2f MiB (%+.1f%%). Allowed without a reason: %s%%.\n", change / 1048576, pct, max
  exit (pct > max) ? 1 : 0
}'
