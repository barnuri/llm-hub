---
name: record-demo
description: >
  Record the llm-hub demos as both GIF and MP4: the UI tour (docs/demo.*) and the terminal demo
  of Claude Code through the hub (docs/copilot/images/demo-live.*), then check every frame for
  private data. Use when the UI or the launcher output changed and the README media is stale, or
  when asked to re-record, refresh or verify the demo.
  Triggers: "record the demo", "update demo.gif", "re-record the terminal demo", "demo mp4".
allowed-tools: Bash, Read, Grep, Glob, Edit, Write
---

# Record the demos

The repo is public. A recording must show no e-mail, user name, home path, internal host, token,
organization or quota owner.

## Steps

1. Work in a git worktree. Keep the hub running on `127.0.0.1:8888` with real data and the Copilot profile. Do not restart it.
2. UI tour: `DEMO_BROWSER_CHANNEL=chrome npm run record-demo` (omit the variable when Playwright's own Chromium is installed).
   It writes `docs/demo.gif` and `docs/demo.mp4`. The script redacts e-mails, hostnames other than
   `localhost`/`127.0.0.1`, API keys and tokens (`sk-`, `ghp_`, `gho_`, `github_pat_`, `Bearer`), masked keys such as `abcd...wxyz`,
   and account, owner, org and tenant values it reads from `/api/profiles`, `/api/keys` and `/api/setup`.
   Add more literals with `DEMO_REDACT="name1,name2"`.
3. Terminal demo: `npm run record-demo:terminal` (needs `vhs`, `ffmpeg`, `jq` and `claude` on PATH).
   `scripts/demo/record-terminal.sh` runs `scripts/demo/terminal.tape` under `env -i` with `HOME=/tmp/demo/home`,
   cwd `/tmp/demo/work`, prompt `$ ` and `scripts/demo/statusline.sh`. It shows the prompt, the reply, the status line and the `/model` picker.
   It writes `docs/copilot/images/demo-live.gif` and `.mp4`.
4. Keep each GIF under 8 MB and each MP4 H.264, `yuv420p`, `+faststart`. The scripts already encode that. Check with `ls -la`.
5. Update README or docs links only when a file name changes.

## Privacy checklist (do not skip)

Extract a frame every 2 s and read the images:

```sh
mkdir -p "$TMPDIR/frames"
ffmpeg -loglevel error -i docs/demo.mp4 -vf "fps=1/2,scale=800:-1,tile=3x3" "$TMPDIR/frames/ui%d.png"
ffmpeg -loglevel error -i docs/copilot/images/demo-live.mp4 -vf "fps=1/2,scale=800:-1,tile=3x3" "$TMPDIR/frames/term%d.png"
```

Look at every image. Reject and redo the recording when a frame shows any of:

- an e-mail address, a user or login name, a home path such as `/Users/<name>`;
- a hostname that is not `localhost` or `127.0.0.1`, or a tenant or organization name;
- an API key, token or a partly masked key;
- a Copilot quota owner or account name;
- a startup dialog or notice that is not part of the story (update banners, trust prompts).

Fix the cause (a redaction pattern, the sanitized env) instead of cropping the frame. Report what you checked.

## Gotchas

- Claude Code asks once to make auto mode the default. The tape presses Enter for it before the prompt.
- Claude Code resolves `/tmp` to `/private/tmp`. `record-terminal.sh` pre-trusts both.
- Do not wait for `networkidle` in the UI tour: the live pages stream and never go idle.
