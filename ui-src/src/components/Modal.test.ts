import { describe, expect, test } from "bun:test";
import { createElement } from "react";
import { renderToStaticMarkup } from "react-dom/server";

import { Modal } from "./Modal";
import { nextFocusIndex } from "./modalA11y";

function render(danger: boolean): string {
  return renderToStaticMarkup(
    createElement(Modal, { title: "Kill stream", danger, onConfirm: () => {}, onCancel: () => {}, children: "body" }),
  );
}

describe("Modal a11y contract", () => {
  test("focus trap index wraps forward and backward", () => {
    expect(nextFocusIndex(0, 3, false)).toBe(1);
    expect(nextFocusIndex(2, 3, false)).toBe(0);
    expect(nextFocusIndex(0, 3, true)).toBe(2);
    expect(nextFocusIndex(2, 3, true)).toBe(1);
    expect(nextFocusIndex(-1, 3, false)).toBe(0);
    expect(nextFocusIndex(-1, 3, true)).toBe(2);
    expect(nextFocusIndex(0, 0, false)).toBe(-1);
  });

  test("renders a styled overlay dialog", () => {
    const html = render(false);
    expect(html).toContain('class="modal-backdrop"');
    expect(html).toContain('class="modal" role="dialog" aria-modal="true" aria-label="Kill stream" tabindex="-1"');
    expect(html).toContain("<h3>Kill stream</h3>");
    expect(html).toContain('class="btn primary"');
  });

  test("keeps the danger style on destructive confirms", () => {
    expect(render(true)).toContain('class="btn danger"');
  });
});
