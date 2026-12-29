import { describe, expect, test } from "bun:test";
import { readFileSync } from "node:fs";
import { partitionToasts } from "./toastsA11y";

describe("Toasts a11y (F-002)", () => {
  test("partitions error and notice toasts into separate groups", () => {
    const items = [
      { id: 1, message: "Saved", isError: false },
      { id: 2, message: "Failed", isError: true },
      { id: 3, message: "Done", isError: false },
    ];

    const { errors, notices } = partitionToasts(items);

    expect(errors.map((t) => t.id)).toEqual([2]);
    expect(notices.map((t) => t.id)).toEqual([1, 3]);
  });

  test("renders error toasts in an assertive alert region and notices in a polite region", () => {
    const source = readFileSync(new URL("./Toasts.tsx", import.meta.url), "utf8");

    // Error toasts must be announced assertively.
    expect(source).toContain('className="toasts-group toasts-errors"');
    expect(source).toContain('aria-live="assertive"');
    expect(source).toContain('role="alert"');

    // Non-error toasts remain polite.
    expect(source).toContain('className="toasts-group toasts-notices"');
    expect(source).toContain('aria-live="polite"');

    // Regression: a single polite live region must not wrap all toasts.
    expect(source).not.toContain('<div className="toasts" aria-live="polite">');
  });
});
