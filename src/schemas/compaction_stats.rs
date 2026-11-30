use std::collections::BTreeMap;

use serde::Serialize;
use utoipa::ToSchema;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum CompactionTrigger {
    Planned,
    Overflow,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, ToSchema)]
pub struct CompactionEvent {
    pub ts_ms: u64,
    pub client: String,
    pub model: String,
    pub stream: String,
    pub previous_prompt_tokens: u64,
    pub prompt_tokens: u64,
    pub served_window: u64,
    pub fill_percent: u64,
    pub trigger: CompactionTrigger,
    pub lost: bool,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, ToSchema)]
pub struct CompactionCount {
    pub total: u64,
    pub lost: u64,
    pub overflow: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, ToSchema)]
pub struct CompactionTotals {
    pub overall: CompactionCount,
    pub by_client: BTreeMap<String, CompactionCount>,
    pub by_model: BTreeMap<String, CompactionCount>,
    pub by_day: BTreeMap<String, CompactionCount>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, ToSchema)]
pub struct CompactionStats {
    pub range: String,
    pub events: Vec<CompactionEvent>,
    pub totals: CompactionTotals,
}
