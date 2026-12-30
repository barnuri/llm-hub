import { describe, expect, test } from "bun:test";
import { createElement } from "react";
import { renderToStaticMarkup } from "react-dom/server";

import type { AliasRow } from "../lib/types";
import { AliasesLoadError, AliasesTable } from "./AliasesScreen";

const alias: AliasRow = {
  name: "opus",
  target: "anthropic/claude-opus-4.5",
  created_ms: 1,
  updated_ms: 2,
};

function renderTable(aliases: readonly AliasRow[]): string {
  return renderToStaticMarkup(
    createElement(AliasesTable, { aliases, onEdit: () => {}, onDelete: () => {} }),
  );
}

describe("AliasesTable", () => {
  test("shows each alias next to its target", () => {
    const html = renderTable([alias]);
    expect(html).toContain("opus");
    expect(html).toContain("anthropic/claude-opus-4.5");
    expect(html).toContain("Delete alias opus");
  });

  test("shows the empty text when no alias exists", () => {
    expect(renderTable([])).toContain("No model aliases yet.");
  });
});

describe("AliasesLoadError", () => {
  test("shows the message and a retry button", () => {
    const html = renderToStaticMarkup(
      createElement(AliasesLoadError, { message: "boom", onRetry: () => {} }),
    );
    expect(html).toContain("boom");
    expect(html).toContain("Retry");
  });
});
