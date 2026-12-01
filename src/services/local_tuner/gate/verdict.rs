//! Stable gate verdicts and limits.

use serde::{Deserialize, Serialize};

/// The final verdict for one model and engine gate attempt.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum GateVerdict {
    Pass,
    TooSlow,
    NoFit,
    BadConfig,
    Unsupported,
    Missing,
}

/// Whether an attempt reached a final verdict or must be retried.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum GateOutcome {
    Final,
    Deferred,
}

/// A gate stage in execution order.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum GateStage {
    G0,
    G1,
    G2,
    G3,
}

/// Machine-readable reason for a gate result.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum GateReason {
    RowMissing,
    FileMissing,
    EngineMissing,
    EstimateOverBudget,
    Contention,
    DuplicateRun,
    NoFitAtLoad,
    ContentionAtLoad,
    UnsupportedArch,
    BadFlags,
    LoadExit,
    LoadTimeout,
    SmokeTimeout,
    RequestRejected,
    EmptyOutput,
    ReasoningOnly,
    IncorrectOutput,
    Crashed,
    Scale10kTimeout,
    Scale20kTimeout,
}

/// Hard per-stage gate limits. Callers can only lower them in tests.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct GateLimits {
    pub load: std::time::Duration,
    pub smoke: std::time::Duration,
    pub scale: std::time::Duration,
}

impl GateLimits {
    /// Returns the production limits from the language-neutral gate contract.
    #[must_use]
    pub const fn production() -> Self {
        Self {
            load: std::time::Duration::from_mins(2),
            smoke: std::time::Duration::from_mins(1),
            scale: std::time::Duration::from_mins(2),
        }
    }

    /// Builds test limits, clamping each value to the production maximum.
    #[cfg(test)]
    #[must_use]
    pub(crate) fn for_tests(
        load: std::time::Duration,
        smoke: std::time::Duration,
        scale: std::time::Duration,
    ) -> Self {
        let production = Self::production();
        Self {
            load: load.min(production.load),
            smoke: smoke.min(production.smoke),
            scale: scale.min(production.scale),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn production_limits_match_the_gate_contract() {
        assert_eq!(
            GateLimits::production(),
            GateLimits {
                load: std::time::Duration::from_mins(2),
                smoke: std::time::Duration::from_mins(1),
                scale: std::time::Duration::from_mins(2),
            }
        );
    }

    #[test]
    fn test_limits_cannot_raise_production_limits() {
        assert_eq!(
            GateLimits::for_tests(
                std::time::Duration::from_secs(200),
                std::time::Duration::from_secs(2),
                std::time::Duration::from_secs(3),
            ),
            GateLimits {
                load: std::time::Duration::from_mins(2),
                smoke: std::time::Duration::from_secs(2),
                scale: std::time::Duration::from_secs(3),
            }
        );
    }
}
