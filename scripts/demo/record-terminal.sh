#!/usr/bin/env bash
# Records the terminal demo to docs/copilot/images/demo-live.{gif,mp4} with vhs and ffmpeg.
# Usage: scripts/demo/record-terminal.sh   (the hub must run on 127.0.0.1:8888 with the Copilot profile)
# It runs the tape with a throwaway HOME, cwd /tmp/demo, a `$ ` prompt and a demo status line,
# so no user name, path, org, token or quota owner reaches the recording.
set -euo pipefail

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
  vhs "$repo/scripts/demo/terminal.tape"

ffmpeg -y -loglevel error -i "$demo/out/terminal.mp4" -c:v libx264 -pix_fmt yuv420p -crf 28 \
  -preset slow -movflags +faststart -an "$out/demo-live.mp4"
ffmpeg -y -loglevel error -i "$demo/out/terminal.mp4" \
  -vf "fps=10,scale=960:-1:flags=lanczos,split[a][b];[a]palettegen=stats_mode=diff[p];[b][p]paletteuse=dither=bayer" \
  "$out/demo-live.gif"
rm -rf "$demo"
echo "wrote $out/demo-live.gif and $out/demo-live.mp4"
