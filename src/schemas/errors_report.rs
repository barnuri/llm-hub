use serde::Serialize;

use super::usage_row::UsageRow;
use crate::services::error_class::{ErrorClass, classify, readable};

/// One failed request. `id` is `None` for the JSON store, which cannot mark rows solved.
#[derive(Serialize)]
pub struct ErrorEntry {
    pub id: Option<i64>,
    /// Unix ms when a person marked the error solved. `None` while open.
    pub resolved_ms: Option<u64>,
    /// What the failure means for the client.
    pub class: ErrorClass,
    #[serde(flatten)]
    pub row: UsageRow,
}

impl ErrorEntry {
    /// Classifies `row` and swaps a binary reason for a readable one.
    #[must_use]
    pub fn new(id: Option<i64>, resolved_ms: Option<u64>, mut row: UsageRow) -> Self {
        let class = classify(row.error.as_deref(), row.status);
        row.reset_ms = row
            .reset_ms
            .or_else(|| class.reset_ms(row.error.as_deref(), row.ts_ms));
        row.error = readable(row.error.take());
        Self {
            id,
            resolved_ms,
            class,
            row,
        }
    }
}

#[derive(Serialize)]
pub struct ErrorsReport {
    pub range: String,
    /// All failed calls in the window, solved included.
    pub total_errors: u64,
    /// Unsolved real failures only.
    pub open_errors: u64,
    /// Real failures including solved ones.
    pub real_errors: u64,
    /// Quota, entitlement and invalid model warnings, including solved ones.
    pub warning_errors: u64,
    pub invalid_model_errors: u64,
    pub unavailable_errors: u64,
    pub unsupported_errors: u64,
    pub budget_errors: u64,
    /// Rate, credit and budget warnings outside the legacy entitlement class.
    pub quota_errors: u64,
    /// Failed attempts a fallback absorbed, so the client did not see them.
    pub recovered_errors: u64,
    /// Failures of a key or model without balance or plan.
    pub entitlement_errors: u64,
    pub recent: Vec<ErrorEntry>,
    /// Every failure in the window grouped by normalized signature, largest first.
    pub groups: Vec<ErrorGroup>,
}

/// A name and how many failures it had in a group.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct NameCount {
    pub name: String,
    pub count: u64,
}

/// Failures that share one normalized signature.
#[derive(Debug, Clone, Serialize)]
pub struct ErrorGroup {
    /// Reset derived from the newest recorded provider retry delay.
    pub reset_ms: Option<u64>,
    /// Key for `POST /api/errors/resolve-group`.
    pub signature: String,
    pub count: u64,
    pub open: u64,
    pub resolved: u64,
    pub first_ts_ms: u64,
    pub last_ts_ms: u64,
    /// Top profiles and models by failure count; the `*_count` fields give the full number.
    pub profiles: Vec<NameCount>,
    pub models: Vec<NameCount>,
    pub profile_count: usize,
    pub model_count: usize,
    /// Raw reason of the newest failure in the group.
    pub sample: Option<String>,
    pub sample_status: u16,
    /// Reporting class shared by every row in this group.
    pub class: ErrorClass,
}
