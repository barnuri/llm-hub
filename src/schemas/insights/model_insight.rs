use serde::Serialize;

use super::error_count::ErrorCount;
use super::harness_insight::HarnessInsight;
use super::model_health::ModelHealth;

/// Speed, stability and health of one model over the insights window.
///
/// Scores are `None` for models that are not ranked (too few calls, or
/// currently failing).
#[derive(Serialize, Debug, Clone, PartialEq)]
pub struct ModelInsight {
    pub model: String,
    pub profile: String,
    pub context_window: Option<u64>,
    pub use_cases: Vec<String>,
    pub summary: Option<String>,
    pub requests: u64,
    pub errors: u64,
    pub success_rate_pct: f64,
    pub consecutive_failures: u64,
    pub health: ModelHealth,
    pub ttft_p50_ms: Option<u64>,
    pub ttft_p95_ms: Option<u64>,
    pub latency_p50_ms: Option<u64>,
    pub decode_tokens_per_sec_p50: Option<f64>,
    pub prefill_tokens_per_sec_p50: Option<f64>,
    pub cache_hit_rate_pct: f64,
    pub tokens_in: u64,
    pub tokens_out: u64,
    pub top_errors: Vec<ErrorCount>,
    pub last_success_ms: Option<u64>,
    pub last_error_ms: Option<u64>,
    pub ranked: bool,
    /// Seed capability tier of the model family, 0-100. Not measured from answers.
    pub quality_score: Option<f64>,
    /// 95% lower bound of the success rate, so few calls cannot score high.
    pub stability_score: Option<f64>,
    pub speed_score: Option<f64>,
    pub overall_score: Option<f64>,
    /// Estimated spend in the window; `None` when the model had no priced calls.
    pub cost_usd: Option<f64>,
    /// Where `cost_usd` comes from: `reported`, `estimated`, `unknown` (no cost known; `cost_usd` is
    /// `None`) or `mixed`. An explicit zero charge is `reported` with `cost_usd` 0.
    pub cost_basis: Option<String>,
    /// Calls whose cost is unknown and not included in `cost_usd`.
    pub cost_unknown_calls: u64,
    /// Native calls with provider-reported tokens (a measured zero included). `tokens_in` and
    /// `tokens_out` still sum every call, estimates included.
    pub tokens_provider_calls: u64,
    /// Native calls whose tokens are estimates.
    pub tokens_estimated_calls: u64,
    /// Native calls that reported no tokens (0 in the totals).
    pub tokens_absent_calls: u64,
    /// Native calls stored before provenance existed; origin unknown, totals unchanged.
    pub tokens_legacy_unknown_calls: u64,
    /// Spend per successful call, in US cents.
    pub cost_per_call_cents: Option<f64>,
    /// Runs on a local profile, so it costs nothing.
    pub free: bool,
    /// Overall score per US cent per successful call. Higher is better value.
    pub value_score: Option<f64>,
    /// Smart Auto attempts this model solved that got a tests, review or user outcome.
    pub verified_outcomes: u64,
    pub verified_passed: u64,
    /// Passing share of `verified_outcomes`; `None` with none.
    pub verified_pass_pct: Option<f64>,
    /// Verified sessions this model led, and how many of them it solved.
    pub sessions_verified: u64,
    pub sessions_solved: u64,
    pub by_harness: Vec<HarnessInsight>,
    pub best_harness: Option<String>,
}
