use serde::Serialize;

/// Today's spend of one dollar quota against an even share of what was left at the start of the
/// UTC day, spread over the days until the quota resets.
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DailyBudget {
    /// Quota name, such as `premium_interactions`.
    pub quota: String,
    /// UTC day as `YYYY-MM-DD`.
    pub day: String,
    /// USD spent since the start of the UTC day. `None` when the store has no reading to start from.
    pub today_used_usd: Option<f64>,
    /// USD left at the start of the UTC day.
    pub remaining_at_day_start_usd: f64,
    /// Days until the reset, counting today.
    pub days_left: u64,
    /// `remaining_at_day_start_usd / days_left`.
    pub allowed_per_day_usd: f64,
    /// True when `today_used_usd` is above `allowed_per_day_usd`.
    pub over_budget: bool,
}
