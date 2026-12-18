import { describe, expect, test } from "bun:test";
import { globMatches } from "./glob";

describe("globMatches", () => {
  test("profile globs match bare model ids, not qualified ids", () => {
    expect(globMatches("gpt-*", "gpt-4o")).toBe(true);
    expect(globMatches("gpt-*", "other/gpt-4o")).toBe(false);
    expect(globMatches("exact", "exact")).toBe(true);
    expect(globMatches("exact", "exact-more")).toBe(false);
  });

  test("globs escape punctuation and support multiple wildcards", () => {
    expect(globMatches("model[1].*", "model[1].latest")).toBe(true);
    expect(globMatches("model[1].*", "model11-latest")).toBe(false);
    expect(globMatches("a*b*c", "axbyc")).toBe(true);
  });
});
