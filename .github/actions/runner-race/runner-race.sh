#!/bin/sh
# Races one job over several runner pools. Matrix jobs named "<group> (<runner>)" form a group; the first success wins.
# A job name without " (<runner>)" is a group of one. Reusable-workflow prefixes ("test / ") are ignored.
# The run-level list holds the latest execution of each job, so a re-run still sees an earlier winner.
# state <group>: prints won, lost or pending. wait <prefix>...: exits 0 when every group that starts with a prefix won,
# 1 when one lost (every runner finished without success). wait-exact <group>: the same for one group, matched exactly.
set -eu

groups() {
  gh api "repos/$GITHUB_REPOSITORY/actions/runs/$GITHUB_RUN_ID/jobs?per_page=100" --paginate \
    --jq '.jobs[] | [(.name | split(" / ") | last), .status, (.conclusion // "-")] | @tsv' |
    awk -F '\t' '{
      group = $1; cut = index(group, " (")
      if (cut > 0) group = substr(group, 1, cut - 1)
      total[group]++
      if ($2 == "completed") finished[group]++
      if ($3 == "success") won[group] = 1
    } END {
      for (group in total) print group "\t" (won[group] ? "won" : finished[group] == total[group] ? "lost" : "pending")
    }'
}

mode=${1:-}
[ $# -ge 2 ] && shift || { echo "usage: runner-race.sh state <group> | wait <prefix>... | wait-exact <group>" >&2; exit 2; }
case $mode in
  state)
    state=$(groups | awk -F '\t' -v group="$1" '$1 == group { print $2 }')
    echo "${state:-pending}"
    ;;
  wait-exact)
    [ $# -eq 1 ] || { echo "wait-exact takes one group" >&2; exit 2; }
    while :; do
      state=$(groups | awk -F '\t' -v group="$1" '$1 == group { print $2 }')
      case ${state:-pending} in
        won) exit 0 ;;
        lost) echo "::error::failed on every runner: $1"; exit 1 ;;
      esac
      sleep "${RUNNER_RACE_POLL_S:-15}"
    done
    ;;
  wait)
    while :; do
      listing=$(groups)
      pending=0
      for prefix; do
        matched=$(printf '%s\n' "$listing" | awk -F '\t' -v prefix="$prefix" 'index($1, prefix) == 1')
        [ -n "$matched" ] || { pending=1; continue; }
        lost=$(printf '%s\n' "$matched" | awk -F '\t' '$2 == "lost" { print $1 }')
        if [ -n "$lost" ]; then
          echo "::error::failed on every runner: $lost"
          exit 1
        fi
        printf '%s\n' "$matched" | grep -q '	pending$' && pending=1
      done
      [ "$pending" = 0 ] && exit 0
      sleep "${RUNNER_RACE_POLL_S:-15}"
    done
    ;;
  *)
    echo "usage: runner-race.sh state <group> | wait <prefix>... | wait-exact <group>" >&2
    exit 2
    ;;
esac
