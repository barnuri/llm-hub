#!/bin/sh
# Demo status line for Claude Code: model, context size and session cost, read from the JSON on stdin.
# Needs jq. It prints nothing personal: no path, user name, org or quota owner.
input=$(cat)
model=$(printf '%s' "$input" | jq -r '.model.display_name // "model"')
used=$(printf '%s' "$input" | jq -r '.context_window.used_percentage // 0 | floor')
size=$(printf '%s' "$input" | jq -r '.context_window.context_window_size // 0 | . / 1000 | floor')
cost=$(printf '%s' "$input" | jq -r '.cost.total_cost_usd // 0')
printf '%s · ctx: %s%% of %sk · auth: llm-hub · cost: $%.2f session' "$model" "$used" "$size" "$cost"
