#!/bin/sh
# Races one job over several runner pools. Matrix jobs named "<group> (<runner>)" form a group; the first success wins.
# A job name without " (<runner>)" is a group of one. Reusable-workflow prefixes ("test / ") are ignored.
# The run-level list holds the latest execution of each job, so a re-run still sees an earlier winner.
# start "<group> (<runner>)": prints yield when another runner of the group started first or already won, else run.
# A job that yielded ends green, so it never counts as a result.
# state <group>: prints won, lost or pending. wait <prefix>...: exits 0 when every group that starts with a prefix won,
# 1 when one lost (every runner finished without success). wait-exact <group>: the same for one group, matched exactly.
set -eu

jobs() {
  gh api "repos/$GITHUB_REPOSITORY/actions/runs/$GITHUB_RUN_ID/jobs?per_page=100" --paginate \
    --jq '.jobs[] | [(.name | split(" / ") | last), .status,
      (if any(.steps[]?; .name == "Yield to the first runner" and .conclusion == "success") then "yielded" else .conclusion // "-" end),
      (.steps[0].started_at // "-"), .id] | @tsv'
}

groups() {
  jobs |
    awk -F '\t' '$3 == "yielded" { next } {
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
[ $# -ge 2 ] && shift || { echo "usage: runner-race.sh start <job> | state <group> | wait <prefix>... | wait-exact <group>" >&2; exit 2; }
case $mode in
  start)
    jobs | awk -F '\t' -v self="$1" '
      BEGIN { group = self; sub(/ \(.*/, "", group) }
      $1 == self { mine = $4; id = $5; next }
      index($1, group " (") == 1 && $3 != "yielded" { other[++n] = $0 }
      END {
        for (i = 1; i <= n; i++) {
          split(other[i], f, "\t")
          earlier = f[2] == "in_progress" && f[4] != "-" && mine != "" && mine != "-" && (f[4] < mine || (f[4] == mine && f[5] + 0 < id + 0))
          if (f[3] == "success" || earlier) { print "yield"; exit }
        }
        print "run"
      }'
    ;;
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
    echo "usage: runner-race.sh start <job> | state <group> | wait <prefix>... | wait-exact <group>" >&2
    exit 2
    ;;
esac
