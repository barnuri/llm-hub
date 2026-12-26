import { describe, expect, test } from "bun:test";
import { createElement } from "react";
import { renderToStaticMarkup } from "react-dom/server";

import type { LocalRecommendation } from "../lib/types";
import { SuggestionPanels } from "./LocalModelsScreen";

const model: LocalRecommendation = {
  key: "qwen3-32b",
  quant: "Q4_K_M",
  params_b: 32,
  size_gb: 19.4,
  agent_quality: 5.2,
  chat_quality: 6.1,
  good_for: "coding agent and chat",
  placement: "gpu",
  tokens_per_second: 12,
  speed: "usable",
};

function render(agents: readonly LocalRecommendation[], note: string | null): string {
  return renderToStaticMarkup(
    createElement(SuggestionPanels, {
      suggestions: { coding_agent: agents, coding_agent_note: note, models: [model] },
      error: null,
      onDownload: () => {},
    }),
  );
}

describe("SuggestionPanels", () => {
  test("shows both lists with their own score", () => {
    const html = render([model], null);
    expect(html).toContain("Coding agent");
    expect(html).toContain("Chat and simple tasks");
    expect(html).toContain("5.2");
    expect(html).toContain("6.1");
    expect(html).not.toContain("chat only");
  });

  test("says why no model fits as a coding agent", () => {
    const note = "No model fits this machine as a coding agent: speed.";
    expect(render([], note)).toContain(note);
  });

  test("shows the loading and the error state", () => {
    const state = (error: string | null) =>
      renderToStaticMarkup(createElement(SuggestionPanels, { suggestions: null, error, onDownload: () => {} }));
    expect(state(null)).toContain("Ranking models");
    expect(state("boom")).toContain("boom");
  });
});
