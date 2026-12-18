import assert from "node:assert/strict";
import test from "node:test";

import { displayLocaleFor } from "./format.mjs";

test("Israeli browsers format dates as DD/MM/YYYY in 24-hour time", () => {
  assert.equal(displayLocaleFor("he-IL"), "en-GB");
  assert.equal(displayLocaleFor("en-IL"), "en-GB");
  assert.equal(
    new Intl.DateTimeFormat("en-GB", { day: "2-digit", month: "2-digit", year: "numeric" }).format(
      new Date(Date.UTC(2026, 11, 3)),
    ),
    "03/12/2026",
  );
});

test("an en-US browser in the Israel time zone also gets DD/MM/YYYY", () => {
  assert.equal(displayLocaleFor("en-US", "Asia/Jerusalem"), "en-GB");
  assert.equal(displayLocaleFor("en-US", "Asia/Tel_Aviv"), "en-GB");
  assert.equal(displayLocaleFor("en-US", "America/New_York"), undefined);
});

test("other browsers keep their own locale", () => {
  assert.equal(displayLocaleFor("en-US"), undefined);
  assert.equal(displayLocaleFor(undefined), undefined);
});
