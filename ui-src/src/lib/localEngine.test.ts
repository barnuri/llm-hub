import { describe, expect, test } from "bun:test";
import { engineBadgeLabel, nextEngineSwitch } from "./localEngine";

describe("localEngine", () => {
  test("engine badge names llama and mistral.rs", () => {
    expect(engineBadgeLabel("llama")).toBe("llama");
    expect(engineBadgeLabel("mistralrs")).toBe("mistral.rs");
  });

  test("engine switch keeps the selected engine and rejects invalid or unchanged values", () => {
    expect(nextEngineSwitch("llama", "llama")).toBeNull();
    expect(nextEngineSwitch("llama", "mistralrs")).toBe("mistralrs");
    expect(nextEngineSwitch("mistralrs", "unknown")).toBeNull();
  });
});
