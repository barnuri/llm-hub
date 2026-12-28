import { expect, test } from "bun:test";
import { categoryCount, categoryFor, reportUrl, statusTone } from "./errorReport";

test("warning links preserve range, calls and category", () => {
  const url = reportUrl("30d", "calls", "invalid_model");
  expect(url).toBe("/errors/warnings?range=30d&view=calls&filter=invalid_model");
  expect(categoryFor("errors/warnings", "invalid_model")).toBe("invalid_model");
  expect(categoryFor("errors/warnings", "other")).toBe("warnings");
  expect(categoryFor("errors", "quota")).toBe("errors");
  expect(categoryFor("errors", "recovered")).toBe("recovered");
});

test("counts come from the complete window even with empty detail", () => {
  const report = { range: "1d", recent: [], groups: [], total_errors: 1067, real_errors: 60, open_errors: 4,
    warning_errors: 1000, recovered_errors: 7, quota_errors: 800, entitlement_errors: 10, budget_errors: 90, invalid_model_errors: 80, unavailable_errors: 15, unsupported_errors: 5 };
  expect(categoryCount(report, "errors", false)).toBe(4);
  expect(categoryCount(report, "errors", true)).toBe(60);
  expect(categoryCount(report, "warnings", true)).toBe(1000);
  expect(categoryCount(report, "quota", true)).toBe(810);
  expect(categoryCount(report, "budget", true)).toBe(90);
  expect(categoryCount(report, "invalid_model", true)).toBe(80);
  expect(categoryCount(report, "unavailable", true)).toBe(15);
  expect(categoryCount(report, "unsupported", true)).toBe(5);
  for (const kind of ["unavailable", "unsupported"] as const) {
    expect(categoryFor("errors/warnings", kind)).toBe(kind);
    expect(statusTone({status: 400, failure_class: kind})).toBe("warn");
  }
  expect(categoryCount(report, "recovered", true)).toBe(7);
  expect(statusTone({ status: 404, failure_class: "invalid_model" })).toBe("warn");
  expect(statusTone({ status: 404, failure_class: "real" })).toBe("danger");
});
