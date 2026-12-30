import { describe, expect, test } from "bun:test";
import { readFileSync } from "node:fs";
import { resolve } from "node:path";

const appSource = readFileSync(resolve(import.meta.dir, "../App.tsx"), "utf8");
const styles = readFileSync(resolve(import.meta.dir, "../styles/components.css"), "utf8");

describe("skip link accessibility contract", () => {
  test("App renders a visible-on-focus skip link to the main content target", () => {
    expect(appSource).toContain('className="skip-link"');
    expect(appSource).toContain('href="#main-content"');
    expect(appSource).toContain("Skip to content");
  });

  test("main content region exposes the skip link target", () => {
    expect(appSource).toMatch(/<main[^>]*id="main-content"/);
    expect(appSource).toMatch(/<main[^>]*tabIndex=\{-1\}/);
  });

  test("skip link styles keep it hidden until keyboard focus", () => {
    expect(styles).toContain(".skip-link");
    expect(styles).toContain(".skip-link:focus");
  });
});
