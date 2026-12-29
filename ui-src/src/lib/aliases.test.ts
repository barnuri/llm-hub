import { describe, expect, test } from "bun:test";

import { aliasNameProblem, withoutAliases } from "./aliases";

describe("aliasNameProblem", () => {
  test("accepts letters, digits, dot, underscore and dash", () => {
    for (const name of ["opus", "opus-4.5", "gpt_5", "A.b_c-9"]) {
      expect(aliasNameProblem(name)).toBeNull();
    }
  });

  test("rejects an empty name", () => {
    expect(aliasNameProblem("  ")).toBe("Enter an alias name.");
  });

  test("rejects a slash and other characters", () => {
    expect(aliasNameProblem("with/slash")).toBe("Use only letters, digits, dot, underscore or dash.");
    expect(aliasNameProblem("with space")).not.toBeNull();
  });

  test("rejects a name longer than 64 characters", () => {
    expect(aliasNameProblem("a".repeat(64))).toBeNull();
    expect(aliasNameProblem("a".repeat(65))).toBe("Use at most 64 characters.");
  });
});

describe("withoutAliases", () => {
  test("drops alias entries and keeps real models", () => {
    const entries = [{ id: "openai/gpt-4o" }, { id: "opus", llm_hub_alias: true }];

    expect(withoutAliases(entries).map((entry) => entry.id)).toEqual(["openai/gpt-4o"]);
  });
});
