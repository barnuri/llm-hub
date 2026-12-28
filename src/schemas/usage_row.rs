use serde::{Deserialize, Serialize};

use crate::schemas::cache_write_source::CacheWriteSource;

#[derive(Serialize)]
pub struct ReportedUsage<'a> {
    #[serde(flatten)]
    row: &'a UsageRow,
    #[serde(skip_serializing_if = "Option::is_none")]
    failure_class: Option<crate::services::error_class::ErrorClass>,
}

impl UsageRow {
    pub fn reported(&self) -> ReportedUsage<'_> {
        ReportedUsage {
            row: self,
            failure_class: (self.status >= crate::consts::ERROR_STATUS_MIN).then(|| {
                crate::services::error_class::classify(self.error.as_deref(), self.status)
            }),
        }
    }
}

#[derive(Debug, Serialize, Clone)]
pub struct UsageRow {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reset_ms: Option<u64>,
    pub ts_ms: u64,
    pub model: String,
    pub profile: String,
    pub status: u16,
    pub latency_ms: u64,
    pub ttft_ms: Option<u64>,
    pub tokens_in: u64,
    pub tokens_out: u64,
    pub cache_read_tokens: u64,
    pub cache_write_tokens: u64,
    /// Labels whether `cache_write_tokens` was reported or only `uncached_input_tokens` is known.
    pub cache_write_source: CacheWriteSource,
    /// Upper-bound estimate when the upstream reports no cache-write count.
    pub uncached_input_tokens: u64,
    #[serde(default, skip_serializing)]
    pub cache_uncached_input_tokens: Option<u64>,
    /// Estimated USD at read time. Not persisted; old JSON store files load as `$0`.
    pub cost_usd: f64,
    /// Failure reason captured for `status >= 400` rows.
    pub error: Option<String>,
    /// Caller signature: User-Agent plus harness markers.
    pub client: Option<String>,
    /// Validated `OpenCode` or Claude Code session ID.
    pub session_id: Option<String>,
    /// Salted Claude Code session key, the same value `selection_events.worker` stores.
    pub worker: Option<String>,
    #[serde(default)]
    pub data_policy: Option<String>,
    #[serde(default)]
    pub served_provider: Option<String>,
    #[serde(default)]
    pub source: Option<String>,
    /// Commit of the hub binary that served the request.
    #[serde(default)]
    pub hub_sha: Option<String>,
    /// Release version of the hub binary that served the request.
    #[serde(default)]
    pub hub_version: Option<String>,
}

// UsageRow needs Deserialize only for the JSON store file.
impl<'de> Deserialize<'de> for UsageRow {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        #[derive(Deserialize)]
        struct Raw {
            reset_ms: Option<u64>,
            ts_ms: u64,
            model: String,
            profile: String,
            status: u16,
            latency_ms: u64,
            #[serde(default)]
            ttft_ms: Option<u64>,
            tokens_in: u64,
            tokens_out: u64,
            #[serde(default)]
            cache_read_tokens: u64,
            #[serde(default)]
            cache_write_tokens: u64,
            #[serde(default)]
            cache_write_source: CacheWriteSource,
            #[serde(default)]
            uncached_input_tokens: u64,
            #[serde(default)]
            cache_uncached_input_tokens: Option<u64>,
            #[serde(default)]
            cost_usd: f64,
            #[serde(default)]
            error: Option<String>,
            #[serde(default)]
            client: Option<String>,
            #[serde(default)]
            session_id: Option<String>,
            #[serde(default)]
            worker: Option<String>,
            #[serde(default)]
            data_policy: Option<String>,
            #[serde(default)]
            served_provider: Option<String>,
            #[serde(default)]
            source: Option<String>,
            #[serde(default)]
            hub_sha: Option<String>,
            #[serde(default)]
            hub_version: Option<String>,
        }
        let raw = Raw::deserialize(d)?;
        Ok(UsageRow {
            reset_ms: raw.reset_ms,
            ts_ms: raw.ts_ms,
            model: raw.model,
            profile: raw.profile,
            status: raw.status,
            latency_ms: raw.latency_ms,
            ttft_ms: raw.ttft_ms,
            tokens_in: raw.tokens_in,
            tokens_out: raw.tokens_out,
            cache_read_tokens: raw.cache_read_tokens,
            cache_write_tokens: raw.cache_write_tokens,
            cache_write_source: raw.cache_write_source,
            uncached_input_tokens: raw.uncached_input_tokens,
            cache_uncached_input_tokens: raw.cache_uncached_input_tokens,
            cost_usd: raw.cost_usd,
            error: raw.error,
            client: raw.client,
            session_id: raw.session_id,
            worker: raw.worker,
            data_policy: raw.data_policy,
            served_provider: raw.served_provider,
            source: raw.source,
            hub_sha: raw.hub_sha,
            hub_version: raw.hub_version,
        })
    }
}
