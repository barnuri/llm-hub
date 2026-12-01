use serde::{Deserialize, Serialize};
use utoipa::ToSchema;

/// One scheduled or active provider cutoff.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize, ToSchema)]
pub struct Cutoff {
    /// Stable runtime identifier.
    pub id: String,
    /// Provider name or `all`.
    pub scope: String,
    /// UTC RFC3339 activation time.
    pub at: String,
    /// Whether the cutoff blocks new requests now.
    pub active: bool,
}
