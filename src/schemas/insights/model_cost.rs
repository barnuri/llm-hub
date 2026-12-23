/// Estimated spend of one model over the insights window.
///
/// `free` is true when the model runs on a local profile, which the hub prices at zero.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct ModelCost {
    /// Known spend: reported charges (including explicit zero) plus price-book estimates.
    pub usd: f64,
    pub free: bool,
    /// Calls whose charge a native report gave, explicit zero included.
    pub reported_calls: u64,
    /// Calls priced from the price book.
    pub estimated_calls: u64,
    /// Native calls whose report had no cost. They add nothing to `usd`.
    pub unknown_calls: u64,
    /// Native calls whose token counts the provider reported (a measured zero included).
    pub tokens_provider_calls: u64,
    /// Native calls whose token counts are estimates.
    pub tokens_estimated_calls: u64,
    /// Native calls that reported no tokens. They add 0 to the token totals.
    pub tokens_absent_calls: u64,
    /// Native calls from before token provenance was stored. Their origin is unknown.
    pub tokens_legacy_unknown_calls: u64,
}
