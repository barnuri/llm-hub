#!/usr/bin/env bash
# Build a PR's binary on GitHub and download it. Usage: scripts/pr-binary.sh <pr> [platform]
# platform: linux-x86_64 | linux-aarch64 | macos-x86_64 | macos-aarch64 (default) | windows-x86_64
# Prints the path of the downloaded binary. Needs `ghx` (or `gh`) logged in.
set -euo pipefail

pr="${1:?usage: scripts/pr-binary.sh <pr> [platform]}"
platform="${2:-macos-aarch64}"
gh_cmd="$(command -v ghx || command -v gh)"
label="build:${platform}"
case "$platform" in
  windows-*) asset="llm-hub-${platform}.exe" ;;
  *) asset="llm-hub-${platform}" ;;
esac
out="${PR_BINARY_DIR:-$HOME/.local/share/llm-hub-pr}/pr${pr}"

sha="$("$gh_cmd" pr view "$pr" --json headRefOid --jq .headRefOid)"
branch="$("$gh_cmd" pr view "$pr" --json headRefName --jq .headRefName)"
# Filter by name, not --workflow: a workflow file that is only on the PR branch is unknown to --workflow.
runs_for_sha() {
  "$gh_cmd" run list --branch "$branch" --event pull_request --limit 100 \
    --json databaseId,workflowName,headSha,createdAt \
    --jq "[.[] | select(.workflowName == \"pr-binary\" and .headSha == \"$sha\")] | sort_by(.createdAt) | reverse | .[].databaseId"
}
mkdir -p "$out"
download() {
  rm -f "$out/$asset"
  "$gh_cmd" run download "$1" -n "${asset}-pr${pr}" -D "$out" >/dev/null 2>&1 && [ -f "$out/$asset" ]
}
finish() {
  chmod +x "$out/$asset"
  echo "$out/$asset"
  exit 0
}

# Reuse a finished build of this commit.
for run in $(runs_for_sha); do
  download "$run" && finish
done

# Otherwise label the PR. A label that is already on it does not fire again, so remove it first.
before="$(runs_for_sha | tr '\n' ' ')"
"$gh_cmd" pr edit "$pr" --remove-label "$label" >/dev/null 2>&1 || true
"$gh_cmd" pr edit "$pr" --add-label "$label" >/dev/null
new=""
for _ in $(seq 1 30); do
  sleep 4
  for run in $(runs_for_sha); do
    case " $before " in *" $run "*) ;; *) new="$run"; break ;; esac
  done
  [ -n "$new" ] && break
done
[ -n "$new" ] || { echo "no new pr-binary run for $sha" >&2; exit 1; }

"$gh_cmd" run watch "$new" --exit-status >&2
download "$new" || { echo "run $new has no artifact ${asset}-pr${pr}" >&2; exit 1; }
finish
