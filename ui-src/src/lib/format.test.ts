import { describe, expect, test } from "bun:test";
import { displayLocaleFor } from "./format";

describe("displayLocaleFor", () => {
  test("Israeli browsers format dates as DD/MM/YYYY in 24-hour time", () => {
    expect(displayLocaleFor("he-IL")).toBe("en-GB");
    expect(displayLocaleFor("en-IL")).toBe("en-GB");
  });

  test("an en-US browser in the Israel time zone also gets DD/MM/YYYY", () => {
    expect(displayLocaleFor("en-US", "Asia/Jerusalem")).toBe("en-GB");
    expect(displayLocaleFor("en-US", "Asia/Tel_Aviv")).toBe("en-GB");
    expect(displayLocaleFor("en-US", "America/New_York")).toBeUndefined();
  });

  test("other browsers keep their own locale", () => {
    expect(displayLocaleFor("en-US")).toBeUndefined();
    expect(displayLocaleFor(undefined)).toBeUndefined();
  });
});
