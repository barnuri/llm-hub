use serde::Deserialize;

/// Admin API request body for creating a model alias.
#[derive(Debug, Deserialize)]
pub struct AliasInput {
    pub name: String,
    pub target: String,
}

/// Admin API request body for changing a model alias target.
#[derive(Debug, Deserialize)]
pub struct AliasUpdateInput {
    pub target: String,
}
