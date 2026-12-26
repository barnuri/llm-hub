import { describe, expect, test } from "bun:test";
import { fitBadge, formatGb, gpuMemoryLabel, recommendPath, speedBadge } from "./localModels";

describe("localModels", () => {
  test("badges name the placement and the speed class", () => {
    expect(fitBadge("split")).toEqual({ label: "GPU + RAM", tone: "warn" });
    expect(speedBadge("too_slow")).toEqual({ label: "too slow", tone: "danger" });
  });

  test("sizes round and report unknown values", () => {
    expect(formatGb(19.3875)).toBe("19.4 GB");
    expect(formatGb(64)).toBe("64 GB");
    expect(formatGb(512.4)).toBe("512 GB");
    expect(formatGb(null)).toBe("unknown");
  });

  test("GPU memory covers unified, discrete and missing", () => {
    expect(gpuMemoryLabel({ unified: true, vram_gb: 0 })).toBe("shared with RAM");
    expect(gpuMemoryLabel({ unified: false, vram_gb: 8 })).toBe("8 GB");
    expect(gpuMemoryLabel({ unified: false, vram_gb: 0 })).toBe("none detected");
  });

  test("the suggestions request passes the free disk when known", () => {
    expect(recommendPath(70.5)).toBe("/api/local/recommend?limit=25&disk_gb=70.5");
    expect(recommendPath(null)).toBe("/api/local/recommend?limit=25");
  });
});
