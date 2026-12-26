import type { PillTone } from "../components/Pill";
import type { LocalHardware, LocalPlacement, LocalSpeedClass } from "./types";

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
