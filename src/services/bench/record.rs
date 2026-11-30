use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::fmt;

/// Selects one benchmark suite.
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum BenchSuite {
    Speed,
    Checks,
    Generic,
    Harness,
}

impl fmt::Display for BenchSuite {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        let value = match self {
            Self::Speed => "speed",
            Self::Checks => "checks",
            Self::Generic => "generic",
            Self::Harness => "harness",
        };
        formatter.write_str(value)
    }
}

/// Describes the outcome of one benchmark case.
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum BenchStatus {
    Pass,
    Fail,
    Timeout,
    Skipped,
    Error,
}

impl fmt::Display for BenchStatus {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        let value = match self {
            Self::Pass => "pass",
            Self::Fail => "fail",
            Self::Timeout => "timeout",
            Self::Skipped => "skipped",
            Self::Error => "error",
        };
        formatter.write_str(value)
    }
}

/// Stores one benchmark result.
#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
pub(crate) struct BenchRecord {
    /// Identifies the result schema version.
    pub schema: u8,
    /// Identifies the evaluated local model.
    pub model: String,
    /// Identifies the benchmark suite.
    pub suite: BenchSuite,
    /// Identifies the benchmark case.
    pub case: String,
    /// Describes the case outcome.
    pub status: BenchStatus,
    /// Stores suite-specific numeric and structured metrics.
    pub metrics: Value,
    /// Stores the UTC start time in ISO 8601 format.
    pub started_at: String,
    /// Stores the elapsed wall time in seconds.
    pub wall_s: f64,
    /// Stores optional human-readable outcome details.
    pub detail: String,
}

#[cfg(test)]
mod tests {
    use super::{BenchStatus, BenchSuite};

    #[test]
    fn suite_and_status__format_as_stable_wire_values() {
        assert_eq!(BenchSuite::Speed.to_string(), "speed");
        assert_eq!(BenchSuite::Checks.to_string(), "checks");
        assert_eq!(BenchSuite::Generic.to_string(), "generic");
        assert_eq!(BenchSuite::Harness.to_string(), "harness");
        assert_eq!(BenchStatus::Pass.to_string(), "pass");
        assert_eq!(BenchStatus::Fail.to_string(), "fail");
        assert_eq!(BenchStatus::Timeout.to_string(), "timeout");
        assert_eq!(BenchStatus::Skipped.to_string(), "skipped");
        assert_eq!(BenchStatus::Error.to_string(), "error");
    }
}
