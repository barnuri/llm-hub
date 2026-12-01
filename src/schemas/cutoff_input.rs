use serde::Deserialize;
use utoipa::ToSchema;

/// Input accepted by `POST /api/cutoffs`.
#[derive(Debug, Deserialize, ToSchema)]
pub struct CutoffInput {
    /// Provider name or `all`.
    pub scope: String,
    /// RFC3339 activation time, local `HH:MM`, or relative duration.
    pub at: Option<String>,
    /// Seconds from the request time until activation.
    pub in_seconds: Option<u64>,
}
