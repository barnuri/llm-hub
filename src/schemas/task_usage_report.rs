#[derive(Clone, Debug, PartialEq)]
pub struct TaskUsageReport {
    pub source: String,
    pub harness: Option<String>,
    pub provider: Option<String>,
    pub model: String,
    pub tokens_in: u64,
    pub tokens_out: u64,
    pub cost_usd: Option<f64>,
    pub duration_ms: u64,
    pub passed: bool,
    pub outcome: String,
    pub trace_id: Option<String>,
    pub data_policy: Option<String>,
    pub task_id: String,
    /// `provider`, `estimate`, `absent`, or None for a legacy report of unknown origin.
    pub usage_source: Option<String>,
}
