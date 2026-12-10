use std::collections::HashMap;
use utoipa::ToSchema;

use serde::Deserialize;

/// Admin API request body for creating or updating a profile.
#[derive(Debug, Deserialize, ToSchema)]
pub struct ProfileInput {
    pub name: String,
    pub display_name: Option<String>,
    pub base_url: String,
    /// Omitted or empty on update => keep the existing key (write-only field).
    pub api_key: Option<String>,
    pub headers: Option<HashMap<String, String>>,
    pub timeout_ms: Option<u64>,
    pub enabled: Option<bool>,
    /// Omitted on update => keep the profile's current setting; a new profile starts on.
    pub keep_warm: Option<bool>,
    pub models: Option<Vec<String>>,
    /// Globs over bare model ids to exclude from everywhere. Omitted on update => keep the current list.
    pub exclude_models: Option<Vec<String>>,
    pub peer: Option<bool>,
    pub peer_allow_lan: Option<bool>,
    pub peer_smart_auto: Option<bool>,
}
