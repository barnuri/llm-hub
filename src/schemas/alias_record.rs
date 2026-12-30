use serde::{Deserialize, Serialize};

/// One model alias: a short name that resolves to a concrete `<profile>/<model>` id.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AliasRecord {
    /// The short alias name, with no `/`.
    pub name: String,
    /// The concrete `<profile>/<model>` id the alias resolves to.
    pub target: String,
    pub created_ms: u64,
    pub updated_ms: u64,
}
