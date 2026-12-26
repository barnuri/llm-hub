import type { PillTone } from "../components/Pill";
import type { DownloadJob, DownloadRequest, DownloadState, LocalHardware, LocalPlacement, LocalSpeedClass } from "./types";

interface Badge {
  readonly label: string;
  readonly tone: PillTone;
}

const SUGGESTION_LIMIT = 25;

const FITS: Readonly<Record<LocalPlacement, Badge>> = {
  gpu: { label: "GPU", tone: "ok" },
  split: { label: "GPU + RAM", tone: "warn" },
  cpu: { label: "CPU only", tone: "neutral" },
};

const SPEEDS: Readonly<Record<LocalSpeedClass, Badge>> = {
  fast: { label: "fast", tone: "ok" },
  usable: { label: "usable", tone: "info" },
  slow: { label: "slow", tone: "warn" },
  too_slow: { label: "too slow", tone: "danger" },
};

export function fitBadge(placement: LocalPlacement): Badge {
  return FITS[placement];
}

export function speedBadge(speed: LocalSpeedClass): Badge {
  return SPEEDS[speed];
}

export function formatGb(gb: number | null): string {
  if (gb === null || !Number.isFinite(gb)) {
    return "unknown";
  }
  return `${gb >= 100 ? Math.round(gb) : Number(gb.toFixed(1))} GB`;
}

export function gpuMemoryLabel(hardware: Pick<LocalHardware, "unified" | "vram_gb">): string {
  if (hardware.unified) {
    return "shared with RAM";
  }
  return hardware.vram_gb > 0 ? formatGb(hardware.vram_gb) : "none detected";
}

/** The suggestions request, limited by the free disk when the hub knows it. */
export function recommendPath(diskFreeGb: number | null): string {
  const query = new URLSearchParams({ limit: String(SUGGESTION_LIMIT) });
  if (diskFreeGb !== null && Number.isFinite(diskFreeGb)) {
    query.set("disk_gb", String(diskFreeGb));
  }
  return `/api/local/recommend?${query.toString()}`;
}

const BYTES_PER_GB = 1e9;
const BYTES_PER_MB = 1e6;

export const LOCAL_ENV_HINT = "LLM_HUB_LOCAL_KIND=local\nLLM_HUB_LOCAL_REGISTRY=<path>";

const JOB_BADGES: Readonly<Record<DownloadState, Badge>> = {
  running: { label: "downloading", tone: "info" },
  paused: { label: "paused", tone: "warn" },
  done: { label: "done", tone: "ok" },
  failed: { label: "failed", tone: "danger" },
};

export function jobBadge(state: DownloadState): Badge {
  return JOB_BADGES[state];
}

export function hasRunningJob(jobs: readonly DownloadJob[]): boolean {
  return jobs.some((job) => job.state === "running");
}

export function formatBytes(bytes: number | null): string {
  if (bytes !== null && bytes < BYTES_PER_GB) {
    return `${Math.round(bytes / BYTES_PER_MB)} MB`;
  }
  return formatGb(bytes === null ? null : bytes / BYTES_PER_GB);
}

/** 0 to 100, or null while the hub does not know the total. */
export function jobPercent(job: Pick<DownloadJob, "done_bytes" | "total_bytes">): number | null {
  if (!job.total_bytes || job.total_bytes <= 0) {
    return null;
  }
  return Math.min(100, Math.floor((job.done_bytes / job.total_bytes) * 100));
}

export function hfSearchPath(term: string): string {
  return `/api/local/hf/search?${new URLSearchParams({ q: term, format: "gguf" }).toString()}`;
}

export function hfFilesPath(repo: string): string {
  return `/api/local/hf/files?${new URLSearchParams({ repo }).toString()}`;
}

/** A registry id from the GGUF file name, without the folder, extension and shard suffix. */
export function defaultModelId(file: string): string {
  const name = file.slice(file.lastIndexOf("/") + 1);
  return name
    .replace(/\.gguf$/i, "")
    .replace(/-\d{5}-of-\d{5}$/, "")
    .toLowerCase();
}

export function downloadRequest(choice: {
  readonly profile: string;
  readonly repo: string;
  readonly file: string;
  readonly id: string;
  readonly ctx: string;
}): DownloadRequest {
  const ctx = Number(choice.ctx);
  return {
    format: "gguf",
    profile: choice.profile,
    repo: choice.repo,
    file: choice.file,
    id: choice.id.trim(),
    ...(Number.isInteger(ctx) && ctx > 0 ? { ctx } : {}),
  };
}
