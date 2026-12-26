import { describe, expect, test } from "bun:test";
import {
  defaultModelId,
  downloadRequest,
  fitBadge,
  formatBytes,
  formatGb,
  gpuMemoryLabel,
  hasRunningJob,
  hfFilesPath,
  hfSearchPath,
  jobBadge,
  jobPercent,
  recommendPath,
  speedBadge,
} from "./localModels";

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

  test("Hugging Face paths ask for GGUF and encode their values", () => {
    expect(hfSearchPath("qwen3 32b")).toBe("/api/local/hf/search?q=qwen3+32b&format=gguf");
    expect(hfFilesPath("org/repo")).toBe("/api/local/hf/files?repo=org%2Frepo");
  });

  test("the default id drops the folder, extension and shard suffix", () => {
    expect(defaultModelId("Q4/Qwen3-32B-Q4_K_M-00001-of-00003.gguf")).toBe("qwen3-32b-q4_k_m");
    expect(defaultModelId("model.GGUF")).toBe("model");
  });

  test("the download request sends ctx only for a positive whole number", () => {
    const choice = { profile: "local", repo: "org/repo", file: "m.gguf", id: " m ", ctx: "" };
    const base = { format: "gguf", profile: "local", repo: "org/repo", file: "m.gguf", id: "m" } as const;
    expect(downloadRequest(choice)).toEqual(base);
    expect(downloadRequest({ ...choice, ctx: "-1" })).toEqual(base);
    expect(downloadRequest({ ...choice, ctx: "8192" })).toEqual({ ...base, ctx: 8192 });
  });

  test("job progress handles an unknown total and never passes 100", () => {
    expect(jobPercent({ done_bytes: 5, total_bytes: null })).toBeNull();
    expect(jobPercent({ done_bytes: 5, total_bytes: 0 })).toBeNull();
    expect(jobPercent({ done_bytes: 1, total_bytes: 3 })).toBe(33);
    expect(jobPercent({ done_bytes: 4, total_bytes: 3 })).toBe(100);
    expect(formatBytes(4_200_000_000)).toBe("4.2 GB");
    expect(formatBytes(36_000_000)).toBe("36 MB");
    expect(formatBytes(null)).toBe("unknown");
  });

  test("only a running job keeps the list polling", () => {
    const job = { id: "a", format: "gguf", done_bytes: 0, total_bytes: null, error: null };
    expect(hasRunningJob([{ ...job, state: "paused" }])).toBe(false);
    expect(hasRunningJob([{ ...job, state: "done" }, { ...job, state: "running" }])).toBe(true);
    expect(jobBadge("failed")).toEqual({ label: "failed", tone: "danger" });
  });
});
