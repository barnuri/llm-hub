import { describe, expect, test } from "bun:test";
import { readFileSync } from "node:fs";

import { FOCUSABLE_SELECTOR, nextFocusIndex, shouldCloseOnBackdrop } from "./modalA11y";

describe("Modal a11y contract (F-001)", () => {
  test("focus trap index wraps forward and backward", () => {
    expect(nextFocusIndex(0, 3, false)).toBe(1);
    expect(nextFocusIndex(2, 3, false)).toBe(0);
    expect(nextFocusIndex(0, 3, true)).toBe(2);
    expect(nextFocusIndex(2, 3, true)).toBe(1);
    expect(nextFocusIndex(-1, 3, false)).toBe(0);
    expect(nextFocusIndex(-1, 3, true)).toBe(2);
    expect(nextFocusIndex(0, 0, false)).toBe(-1);
  });

  test("backdrop close is opt-in and only on the backdrop itself", () => {
    const backdrop = { kind: "backdrop" };
    const panel = { kind: "panel" };
    expect(shouldCloseOnBackdrop(backdrop, backdrop, false)).toBe(false);
    expect(shouldCloseOnBackdrop(backdrop, backdrop, true)).toBe(true);
    expect(shouldCloseOnBackdrop(panel, backdrop, true)).toBe(false);
  });

  test("exposes a focusable selector for dialog controls", () => {
    expect(FOCUSABLE_SELECTOR).toContain("button");
    expect(FOCUSABLE_SELECTOR).toContain("input");
    expect(FOCUSABLE_SELECTOR).toContain("select");
    expect(FOCUSABLE_SELECTOR).toContain("textarea");
    expect(FOCUSABLE_SELECTOR).toContain("[tabindex]");
  });

  test("Modal source wires dialog semantics and keyboard/focus behavior", () => {
    const src = readFileSync(new URL("./Modal.tsx", import.meta.url), "utf8");
    // dialog semantics
    expect(src).toContain('role="dialog"');
    expect(src).toContain("aria-modal={true}");
    expect(src).toContain("aria-label={title}");
    expect(src).toContain("tabIndex={-1}");
    // keyboard/focus behavior
    expect(src).toContain('e.key === "Escape"');
    expect(src).toContain("Tab");
    expect(src).toContain("nextFocusIndex(");
    expect(src).toContain("previousActive.current");
    expect(src).toContain(".focus()");
    // safe backdrop contract
    expect(src).toContain("closeOnBackdrop");
    expect(src).toContain("shouldCloseOnBackdrop(");
    // uses shared helper (keeps logic testable without react-dom)
    expect(src).toContain("./modalA11y");
  });
});
