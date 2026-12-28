import type { ErrorClass, ErrorsRange, ErrorsReport, UsageRow } from "./types";

export const warningFilters = [
  { value: "warnings", label: "All warnings" },
  { value: "quota", label: "Quota & rate limits" },
  { value: "budget", label: "Budget & credits" },
  { value: "invalid_model", label: "Invalid models" },
  { value: "unavailable", label: "Unavailable" },
  { value: "unsupported", label: "Unsupported" },
] as const;

export type WarningFilter = (typeof warningFilters)[number]["value"];
export type Category = WarningFilter | "errors" | "recovered";

export function categoryFor(path: string, filter: string | null): Category {
  if (path === "errors/warnings") {
    return warningFilters.find((item) => item.value === filter)?.value ?? "warnings";
  }
  return filter === "recovered" ? "recovered" : "errors";
}

export function reportUrl(range: ErrorsRange, view: "groups" | "calls", category: Category): string {
  const path = category === "errors" || category === "recovered" ? "/errors" : "/errors/warnings";
  const query = new URLSearchParams({ range });
  if (view === "calls") query.set("view", view);
  if (category !== "errors" && category !== "warnings") query.set("filter", category);
  return `${path}?${query}`;
}

export function categoryCount(report: ErrorsReport, category: Category, solved: boolean): number {
  switch (category) {
    case "errors": return solved ? report.real_errors : report.open_errors;
    case "recovered": return report.recovered_errors;
    case "warnings": return report.warning_errors;
    case "quota": return report.quota_errors + report.entitlement_errors;
    case "budget": return report.budget_errors;
    case "invalid_model": return report.invalid_model_errors;
    case "unavailable": return report.unavailable_errors;
    case "unsupported": return report.unsupported_errors;
  }
}

export const classLabels: Record<ErrorClass, string> = {
  real: "Error", recovered: "Recovered", entitlement: "Entitlement", quota: "Quota / rate limit",
  budget: "Budget / credits", invalid_model: "Invalid model",
  unavailable: "Provider unavailable", unsupported: "Unsupported request",
};

export function statusTone(row: Pick<UsageRow, "failure_class" | "status">) {
  if (row.status < 400) return "ok";
  if (row.failure_class === "recovered") return "info";
  return row.failure_class && row.failure_class !== "real" ? "warn" : "danger";
}
