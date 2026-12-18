import assert from "node:assert/strict";
import test from "node:test";

import { globMatches } from "./glob.mjs";

test("profile globs match bare model ids, not qualified ids", () => {
  assert.equal(globMatches("gpt-*", "gpt-4o"), true);
  assert.equal(globMatches("gpt-*", "other/gpt-4o"), false);
  assert.equal(globMatches("exact", "exact"), true);
  assert.equal(globMatches("exact", "exact-more"), false);
});

test("globs escape punctuation and support multiple wildcards", () => {
  assert.equal(globMatches("model[1].*", "model[1].latest"), true);
  assert.equal(globMatches("model[1].*", "model11-latest"), false);
  assert.equal(globMatches("a*b*c", "axbyc"), true);
});
