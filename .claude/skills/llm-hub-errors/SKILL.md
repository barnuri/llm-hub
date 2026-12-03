---
name: llm-hub-errors
description: >
  Read every error llm-hub recorded (the /api/errors feed, the profile health flags, the
  per-profile logs and the launchd logs), group them by root cause, fix the ones the code can
  fix in the llm-hub repo, rebuild and reinstall the service, and report what is left and why.
  Use when llm-hub shows failing requests or unhealthy profiles, when a client (Codex, Claude
  Code) reports an error from the hub, or to clear the error list.
  Triggers: "fix llm-hub errors", "solve the hub errors", "failed upstream profiles", "why is
  profile X unhealthy", "clear the errors in llm hub", "codex fails through the hub".
allowed-tools: Bash, Read, Grep, Glob, Edit, Write, AskUserQuestion
---

# llm-hub-errors

Run from the repo root. Hub: `http://127.0.0.1:8888`. Read the repo `CLAUDE.md` first: it sets the
latency rules and the rebuild steps. Read `local.md` in this folder if it exists. It holds
machine-specific paths and overrides the defaults below.

Read-only collection never needs approval. Editing source, tests, and the rebuild do not need
approval either. Marking rows solved for a fixed `code` group (step 9) needs no approval. Ask
(AskUserQuestion) only before a profile `DELETE`, a `.env` change, or a publish.

## Two error sources

- **Upstream errors** reach the feed: the hub sent the request and the upstream answered with an
  error. They are rows in `/api/errors` and the `requests` table.
- **Local rejections** never reach the feed or the logs: the hub answers before any upstream
  attempt (prompt over the known limit, image refused, no eligible `hub/*` model, body too
  large). A response without the `x-llm-hub-attempts` header came from the hub itself.

When the user brings an error from a client (Codex, Claude Code, opencode) or an external report
or patch, reproduce it first with `curl -si` against the hub, using the same endpoint, model and
`stream` value. Read the status, the `x-llm-hub-attempts` header and the body. Do not conclude
"no errors" from an empty feed.

## Steps

0. Client report or external patch only: reproduce as above and add the group to step 5.
1. Collect. Run in parallel:
   - `curl -s "http://127.0.0.1:8888/api/errors?range=7d"`. The open set is the `recent[]` rows with
     `resolved_ms` null: `... | jq '[.recent[] | select(.resolved_ms == null)]'`.
   - `curl -s http://127.0.0.1:8888/api/profiles`
   - `curl -s http://127.0.0.1:8888/healthz`
   - `launchctl print gui/$(id -u)/com.barnuri.llm-hub | head -40`
2. Test each enabled profile: `curl -s -X POST http://127.0.0.1:8888/api/profiles/<name>/test`.
   Managed profiles start on demand. The test starts them first.
3. Count by volume before you group. The feed returns at most 200 rows, so a flood hides behind
   it. Find the biggest sources in the DB, by client and by routing, for the last 7 days:
   `sqlite3 -readonly llm-hub.db "select client, routed_by, model, status, count(*), datetime(max(ts_ms)/1000,'unixepoch') from requests where status>=400 and ts_ms>(strftime('%s','now')-604800)*1000 group by 1,2,3,4 order by 5 desc limit 15;"`
   A `client` of `llm-hub/media-fallback` is the hub's own caption call. A `routed_by` of
   `smart-auto:*` is a Smart Auto request. `pinned` is a client that named the model.
   Read the DB for the full picture (read-only). Only rows in the open set from step 1 are current:
   `sqlite3 -readonly llm-hub.db "select datetime(ts_ms/1000,'unixepoch','localtime'), profile, model, status, substr(error,1,160) from requests where status>=400 order by ts_ms desc limit 200;"`
4. Read the process logs: `logs/<profile>.log` and `logs/auto-reinstall.log`. Take the last 50
   lines of each. Strip ANSI codes first. Also tail the launchd stderr log named in the plist.
5. Group only the open errors (`resolved_ms` null) by signature (profile + status + the first 90 chars of the message). For
   each group, state the cause and mark it:
   - `code`: the source can fix it. Find the path with Grep and fix it.
   - `config`: a `.env` value or the upstream account is wrong. Report the fix. Do not edit `.env`
     without asking.
   - `upstream`: a rate limit, outage, or timeout the hub cannot change. Report it. Check whether
     the last 24 hours still show it. Old rows are history.
   - `local`: the hub rejected the request itself (see "Two error sources"). Treat it as `code`
     when the rejection is wrong for a valid request.
6. Fix each `code` group with a test next to the code. Follow "Fix rules" below. Read
   `CLAUDE.local.md` first. When it forbids local Rust builds and tests, do not run `cargo`:
   open a PR with auto-merge and let CI test it.
7. Ship. With local builds allowed: `npm run build:ui` (only when `ui-src/` changed),
   `cargo build --release`, `./target/release/llm-hub service install`. With CI only: wait for
   the release, then `llm-hub update` and `llm-hub service handover`. Then
   `curl -s http://127.0.0.1:8888/healthz` must print `ok` and `llm-hub --version` must show the
   new version. A running process keeps its old code: compare the process start time with the
   binary time (`ps -o lstart -p <pid>`, `ls -l ~/.local/bin/llm-hub`).
8. Verify. Re-run steps 1 and 2. Every profile that was failing must show `healthy: true`, or a
   stated reason in step 5. Count the open rows from the last 24 hours in the feed. Expect zero from fixed causes.
9. Mark solved. Always do this once verify passes. Do not ask. Mark every group you fixed in
   this run, and only those. Leave `config` groups open. Leave an `upstream` group open while the last
   24 hours still show it. When an `upstream` (third party) group has no rows in the last 24 hours
   and the profile test passes, suggest marking it solved and ask once with a question that lists
   the groups. Mark them only on a yes. A newer occurrence reopens the reason, so nothing is lost.
   For the open rows of the groups to mark with a non-null `id`, run
   `curl -s -X POST http://127.0.0.1:8888/api/errors/resolve -H 'Content-Type: application/json' -d '{"ids":[...],"solved":true}'`
   (max 500 ids per call). Marking a reason also covers its older occurrences. A newer occurrence
   of a solved reason shows as open again. Use `"solved":false` only to reopen rows the user names.

## Known signatures (check these first)

| Signature | Cause | Status |
|---|---|---|
| `profile <managed> healthy: false`, test returns 404 on `/v1/models` | whisper-server has no models route | fixed: static-model profiles count a 404 as up |
| `profile <managed> healthy: false`, `connection refused` on test | managed process was stopped by the idle reaper | fixed: the test starts the process first |
| `"thinking.type.enabled" is not supported` (400, copilot native) | Haiku 5.5 wants adaptive thinking | fixed: native body rewrites enabled to adaptive |
| `The use of the web search tool is not supported` (400) | server tools sent to Copilot native | fixed: `drop_server_tools` |
| `404 page not found` on `copilot/gpt-*-terra` | model is Responses-only | check bridged route still serves it |
| `no model endpoints available given user constraints` (400, copilot) with client `llm-hub/media-fallback` | the media fallback caption model (`LLM_HUB_MEDIA_FALLBACK_VISION_MODEL`) is refused by Copilot, and a failed caption was not cached, so every turn that resent the image called it again (4,988 calls in one case) | fixed: a failure is remembered for 60 seconds per image. If it persists, config: pick another vision model |
| `updated to vX, but service handover failed: service disappeared before update handover` | the updater runs inside the hub, and the handover skipped the current pid, so it saw no hub | fixed: handover counts the current process |
| `429` / `503` / `402 out of credits` on `smart-auto:*` rows with "retried on the next fallback" | the first candidate failed and the next served the request | upstream or config (402: top up that gateway account). Report only |
| `429 too many requests` bursts | Copilot rate limit | upstream, report only |
| `599 connect error ... githubcopilot.com` | network or Copilot outage | upstream, report only |
| `408 Timed out reading request body` | very large request on Copilot | upstream or client, report only |
| `a prompt of about N tokens is over the known limit of L tokens` (400, local, not in the feed) | the estimate is body bytes / 4, so large `encrypted_content` reasoning items and JSON escaping count as tokens. The hub refuses above 150% of the known limit | fixed: on `/v1/responses` the estimate never refuses alone. A too-small model is still skipped while a fallback remains |
| Copilot 400 `model_max_prompt_tokens_exceeded` on `/responses`, Codex ends the turn | Codex compacts only on `code: context_length_exceeded` (as an HTTP 400 from Codex 0.169, before that only in a `response.failed` event) | fixed for Codex 0.169 and later: the built-in extension `src/ext/builtin/copilot_context_code.rs` renames the code and keeps the 400 |
| `upstream stream error, closing translated stream: error decoding response body` on `llama_swap/*`, or HTTP 200 with an empty body; llama-swap logs `recovered from upstream disconnection during streaming` | llama-server stream stall (process at 0% CPU); a non-streaming request to the same model still answers | config, not hub code: add `--reasoning off` to the model's registry row. See `docs/local-models.md` |
| `request cancelled ... model=llama_swap/<dense 31B>` after about 5 minutes | prefill of an agent prompt (20k-94k tokens) at about 70-110 tokens/s | capacity, report only: use a smaller or MoE model. See `docs/local-models.md` |

## Fix rules

Learned from a reviewed external patch for the two rows above.

- Keep the default behavior. A status code, an error code and an SSE-versus-JSON body are client
  contracts. Change only the field the client needs, and only for the case that fails.
- Fix the cause, not the check. When a local estimate rejects valid requests, make the estimate
  better or let the upstream decide only when no other candidate remains. Do not remove the check
  for a whole endpoint: it also skips a too-small model so the next fallback serves the request.
  A 400 is never retried, so a removed skip turns a served request into a client error.
- Check the client's parser before you shape an error for it. Read the client source for the
  version the user runs (for Codex: `codex-rs/codex-api/src/api_bridge.rs` and
  `codex-rs/codex-api/src/sse/responses.rs`).
- Keep provider-specific logic out of `deliver()` and the attempt loop. Put it in its own module
  under `src/services/` behind an opt-in or a provider check.
- Reproduce with a real request shape. A synthetic body (for example trailing whitespace) proves
  the mechanism, not that real clients hit it.
- Add a test for the default path next to the fix. For context limits, run the fallback tests
  too: `cargo test --lib known_limit`.

## Report format

Lead with the result line: `N profiles healthy of M, K error groups fixed, J left (upstream)`.
Then one line per group: code, status, test name. Use absolute paths for any file you wrote.
End with one next action.
