import { describe, expect, test } from "bun:test";
import { existsSync } from "node:fs";
import { join } from "node:path";

import benchmarks from "../../../data/model-benchmarks.json";
import { modelVendor } from "./modelVendor";

const CASES: readonly (readonly [string, string | null])[] = [
  ["anthropic/claude-sonnet-5-5[1m]", "claude"],
  ["copilot/gpt-5.6-sol", "openai"],
  ["openai/o3-mini", "openai"],
  ["x/gpt-5-1-codex", "openai"],
  ["vertex/gemini-3-flash", "gemini"],
  ["local/gemma-3n-e4b", "gemma"],
  ["local/qwen4-35b-q8", "qwen"],
  ["unsloth/Qwen3-30B-A3B-GGUF", "qwen"],
  ["ds/deepseek-r1-distill-qwen-14b", "deepseek"],
  ["groq/llama-3.3-70b", "meta"],
  ["nvidia/llama-3-1-nemotron-70b", "nvidia"],
  ["x/devstral-2512", "mistral"],
  ["x/codestral-25-01", "mistral"],
  ["x/glm-5-3", "zhipu"],
  ["x/chatglm3-6b", "zhipu"],
  ["x/kimi-k3", "kimi"],
  ["x/grok-4", "grok"],
  ["x/phi-4-mini", "microsoft"],
  ["x/minimax-m3", "minimax"],
  ["x/command-r-plus", "cohere"],
  ["x/codegemma-1-1-2b", "gemma"],
  ["local/flint-v1.1-q4", null],
  ["llama_swap/ornith-1.5-9b", null],
  ["x/gpt4all-13b-snoozy", null],
  ["ollama/flint", null],
  ["ollama/llama3", "meta"],
  ["auto", null],
];

describe("modelVendor", () => {
  test.each(CASES)("%s -> %s", (id, icon) => {
    expect(modelVendor(id)?.icon ?? null).toBe(icon);
  });

  test("every icon it can return for a benchmark key has an SVG file", () => {
    const icons = new Set(benchmarks.models.flatMap((model) => modelVendor(model.key)?.icon ?? []));
    const missing = [...icons].filter(
      (icon) => !existsSync(join(import.meta.dir, "..", "assets", "vendor-icons", `${icon}.svg`)),
    );
    expect(missing).toEqual([]);
  });
});
