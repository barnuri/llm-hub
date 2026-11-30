#!/usr/bin/env bash
# Records a terminal demo with vhs and ffmpeg: `terminal` (default) writes docs/copilot/images/demo-live.{gif,mp4},
# `status-line` writes docs/copilot/images/claude-status-line.{gif,mp4}.
# Usage: scripts/demo/record-terminal.sh [terminal|status-line]   (the hub must run on 127.0.0.1:8888 with the Copilot profile)
# It runs the tape with a throwaway HOME, cwd /tmp/demo, a `$ ` prompt and a demo status line,
# so no user name, path, org, token or quota owner reaches the recording.
set -euo pipefail

kind=${1:-terminal}
case "$kind" in
  terminal) name=demo-live ;;
  status-line) name=claude-status-line ;;
  *) echo "usage: $0 [terminal|status-line]" >&2; exit 2 ;;
esac
repo=$(cd "$(dirname "$0")/../.." && pwd)
out="$repo/docs/copilot/images"
work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT

demo=/tmp/demo
rm -rf "$demo"
mkdir -p "$demo/home/.claude" "$demo/work" "$work/bin"
cp "$repo/scripts/demo/statusline.sh" "$demo/home/statusline.sh"
cat > "$demo/home/.claude/settings.json" <<JSON
{"statusLine": {"type": "command", "command": "sh /tmp/demo/home/statusline.sh"}, "theme": "dark", "permissions": {"defaultMode": "default"}, "skipAutoPermissionPrompt": true}
JSON
cat > "$demo/home/.claude.json" <<JSON
{"hasCompletedOnboarding": true, "theme": "dark", "projects": {"/tmp/demo/work": {"hasTrustDialogAccepted": true}, "/private/tmp/demo/work": {"hasTrustDialogAccepted": true}}}
JSON
ln -s "$(command -v llm-hub)" "$work/bin/llm-hub"
ln -s "$(command -v claude)" "$work/bin/claude"
ln -s "$(command -v jq)" "$work/bin/jq"

mkdir -p "$demo/out"
cd "$demo/work"
env -i HOME="$demo/home" USER=demo LOGNAME=demo DISABLE_AUTOUPDATER=1 TERM=xterm-256color LANG=en_US.UTF-8 \
  PATH="$work/bin:/opt/homebrew/bin:/usr/bin:/bin" \
  vhs "$repo/scripts/demo/$kind.tape"

ffmpeg -y -loglevel error -i "$demo/out/$kind.mp4" -c:v libx264 -pix_fmt yuv420p -crf 28 \
  -preset slow -movflags +faststart -an "$out/$name.mp4"
ffmpeg -y -loglevel error -i "$demo/out/$kind.mp4" \
  -vf "fps=10,scale=960:-1:flags=lanczos,split[a][b];[a]palettegen=stats_mode=diff[p];[b][p]paletteuse=dither=bayer" \
  "$out/$name.gif"
rm -rf "$demo"
echo "wrote $out/$name.gif and $out/$name.mp4"
