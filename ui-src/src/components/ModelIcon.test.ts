import { expect, test } from "bun:test";
import { existsSync } from "node:fs";
import { createElement } from "react";
import { renderToStaticMarkup } from "react-dom/server";

import { ModelIcon } from "./ModelIcon";

test("resolves vendor marks outside Vite", () => {
  const html = renderToStaticMarkup(createElement(ModelIcon, { id: "anthropic/claude-sonnet" }));
  const icon = new URL("../assets/vendor-icons/claude.svg", import.meta.url);
  expect(existsSync(icon)).toBe(true);
  expect(html).toContain(`src="${icon.href}"`);
});

test("keeps the fallback for unknown models", () => {
  const html = renderToStaticMarkup(createElement(ModelIcon, { id: "auto" }));
  expect(html).toContain("model-icon-unknown");
});
