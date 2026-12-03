// The backend sends UTC. The browser shows the local time zone, 24-hour, and the user's date order.
// Israel uses en-GB because he-IL prints dots (03.12.2026); en-GB prints DD/MM/YYYY.
const ISRAEL_REGION = /-IL\b/i;
const ISRAEL_ZONES = new Set(["Asia/Jerusalem", "Asia/Tel_Aviv", "Israel"]);

/**
 * The Intl locale for a browser. Israel gets en-GB, the only Intl locale that prints DD/MM/YYYY.
 * An Israeli browser often has an en-US language, so the time zone also counts.
 */
export function displayLocaleFor(language: string | undefined, timeZone?: string): string | undefined {
  const israeliLanguage = language !== undefined && ISRAEL_REGION.test(language);
  return israeliLanguage || (timeZone !== undefined && ISRAEL_ZONES.has(timeZone)) ? "en-GB" : undefined;
}

const LOCALE = displayLocaleFor(
  typeof navigator === "undefined" ? undefined : navigator.language,
  Intl.DateTimeFormat().resolvedOptions().timeZone,
);
const TIME_FORMAT = new Intl.DateTimeFormat(LOCALE, {
  hour: "2-digit",
  minute: "2-digit",
  second: "2-digit",
  hourCycle: "h23",
});
const DAY_FORMAT = new Intl.DateTimeFormat(LOCALE, { month: "short", day: "numeric" });
const DATE_FORMAT = new Intl.DateTimeFormat(LOCALE, { day: "2-digit", month: "2-digit", year: "numeric" });
const HOUR_MINUTE_FORMAT = new Intl.DateTimeFormat(LOCALE, { hour: "2-digit", minute: "2-digit", hourCycle: "h23" });
const WEEKDAY_DAY_FORMAT = new Intl.DateTimeFormat(LOCALE, { weekday: "short", day: "numeric" });

export function formatHourMinute(tsMs: number): string {
  return HOUR_MINUTE_FORMAT.format(tsMs);
}

export function formatWeekdayDay(tsMs: number): string {
  return WEEKDAY_DAY_FORMAT.format(tsMs);
}

export function formatTime(tsMs: number): string {
  return TIME_FORMAT.format(tsMs);
}

/** Time only for today, otherwise short date plus time, so older rows are not ambiguous. */
export function formatDateTime(tsMs: number): string {
  const date = new Date(tsMs);
  if (date.toDateString() === new Date().toDateString()) {
    return TIME_FORMAT.format(date);
  }
  return `${DAY_FORMAT.format(date)}, ${TIME_FORMAT.format(date)}`;
}

export function formatDate(tsMs: number): string {
  return DATE_FORMAT.format(tsMs);
}

export function formatNumber(value: number, digits = 0): string {
  if (!Number.isFinite(value)) {
    return "—";
  }
  return value.toLocaleString(undefined, {
    maximumFractionDigits: digits,
    minimumFractionDigits: digits > 0 ? Math.min(digits, 1) : 0,
  });
}

/** Rounds to a short unit: 950 → 950, 1000 → 1k, 1500000 → 1.5m. */
export function formatCompact(value: number): string {
  if (!Number.isFinite(value)) {
    return "—";
  }
  const abs = Math.abs(value);
  if (abs >= 1_000_000) {
    return `${Number((value / 1_000_000).toFixed(1))}m`;
  }
  if (abs >= 1_000) {
    return `${Number((value / 1_000).toFixed(1))}k`;
  }
  return formatNumber(value, 1);
}

export function formatMs(value: number): string {
  if (!value) {
    return "—";
  }
  if (value >= 1000) {
    return `${formatNumber(value / 1000, 2)} s`;
  }
  return `${formatNumber(value)} ms`;
}

export function formatTps(value: number): string {
  if (!value) {
    return "—";
  }
  return `${formatNumber(value, value >= 100 ? 0 : 1)} tok/s`;
}

export function formatPct(value: number): string {
  if (!Number.isFinite(value)) {
    return "—";
  }
  return `${formatNumber(value, 1)}%`;
}

export function formatUsd(value: number): string {
  if (!Number.isFinite(value) || value === 0) {
    return "$0.00";
  }
  if (value > 0 && value < 0.01) {
    return `$${value.toLocaleString(undefined, {
      minimumFractionDigits: 4,
      maximumFractionDigits: 6,
    })}`;
  }
  return `$${value.toLocaleString(undefined, {
    minimumFractionDigits: 2,
    maximumFractionDigits: 2,
  })}`;
}


export function errorText(err: unknown): string {
  return err instanceof Error ? err.message : String(err);
}
