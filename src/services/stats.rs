use std::collections::{BTreeSet, HashMap};
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};

use dashmap::DashMap;
use hdrhistogram::Histogram;
use serde::Serialize;

use crate::consts::{STATS_MAX_MODEL_KEYS, STATS_OVERFLOW_KEY};
use crate::schemas::keep_warm_summary::KeepWarmSummary;
use crate::services::error_class::is_hidden_failure;
use crate::services::harness::is_keep_warm;
use crate::services::pricing::{split_cached_input, split_cached_input_for};

#[derive(Default)]
pub struct EntryStats {
    requests: AtomicU64,
    errors: AtomicU64,
    tokens_in: AtomicU64,
    tokens_out: AtomicU64,
    cache_read_tokens: AtomicU64,
    cache_write_tokens: AtomicU64,
    uncached_input_tokens: AtomicU64,
    latency_ms: Mutex<Option<Histogram<u64>>>,
    ttft_ms: Mutex<Option<Histogram<u64>>>,
    /// Tokens/sec × 100 (centi-tps) so hdrhistogram can store them as u64.
    tokens_per_sec_x100: Mutex<Option<Histogram<u64>>>,
    tokens_per_sec_sum_x100: AtomicU64,
    tokens_per_sec_samples: AtomicU64,
}

#[derive(Serialize, Clone, Debug)]
pub struct EntrySnapshot {
    pub key: String,
    pub requests: u64,
    pub errors: u64,
    pub tokens_in: u64,
    pub tokens_out: u64,
    pub cache_read_tokens: u64,
    pub cache_write_tokens: u64,
    #[serde(skip)]
    pub uncached_input_tokens: u64,
    pub p50_ms: u64,
    pub p95_ms: u64,
    pub ttft_p50_ms: u64,
    pub ttft_p95_ms: u64,
    pub tokens_per_sec_p50: f64,
    pub tokens_per_sec_avg: f64,
    pub cost_usd: f64,
}

#[derive(Serialize, Clone, Debug, Default)]
pub struct OverviewSnapshot {
    pub requests: u64,
    pub errors: u64,
    pub tokens_in: u64,
    pub tokens_out: u64,
    pub cache_read_tokens: u64,
    pub cache_write_tokens: u64,
    pub cache_hit_rate_pct: f64,
    pub p50_ms: u64,
    pub p95_ms: u64,
    pub ttft_p50_ms: u64,
    pub ttft_p95_ms: u64,
    pub tokens_per_sec_p50: f64,
    pub tokens_per_sec_avg: f64,
    pub cost_usd: f64,
    /// Keep-warm pings and their estimated savings, flattened into the overview.
    #[serde(flatten)]
    pub keep_warm: KeepWarmSummary,
}

#[derive(Serialize)]
pub struct StatsSnapshot {
    pub range: String,
    pub persistent: bool,
    pub filterable: bool,
    pub overview: OverviewSnapshot,
    pub profiles: Vec<EntrySnapshot>,
    pub models: Vec<EntrySnapshot>,
    #[serde(default)]
    pub pricing: crate::services::pricing::PricingMeta,
    /// `hour` for `1d`, `day` for `7d`, empty when the window has no series.
    #[serde(default)]
    pub series_bucket: String,
    #[serde(default)]
    pub series: Vec<SeriesPoint>,
}

#[derive(Serialize, Clone, Debug, Default)]
pub struct SeriesPoint {
    pub ts_ms: u64,
    pub key: String,
    pub requests: u64,
    pub tokens_in: u64,
    pub tokens_out: u64,
    pub cache_read_tokens: u64,
    pub cache_write_tokens: u64,
    #[serde(skip)]
    pub uncached_input_tokens: u64,
    pub cost_usd: f64,
}

/// Token counts scraped from an upstream usage object.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ScrapedUsage {
    pub tokens_in: u64,
    pub tokens_out: u64,
    pub cache_read_tokens: u64,
    pub cache_write_tokens: u64,
}

/// In-memory, lock-free-on-read stats. Model keys come from caller input, so
/// the map is capped: past `STATS_MAX_MODEL_KEYS` new names bucket into "other".
#[derive(Default)]
pub struct StatsRegistry {
    by_profile: DashMap<String, EntryStats>,
    by_model: DashMap<String, EntryStats>,
    /// Combined latency/ttft/tps histograms for the overview tiles.
    overall: EntryStats,
}

pub const SERIES_HOUR_MS: u64 = 3_600_000;
pub const SERIES_DAY_MS: u64 = 86_400_000;

#[derive(Debug, Default)]
pub struct RequestOutcome {
    pub profile: String,
    pub model_key: String,
    pub status: u16,
    pub ts_ms: u64,
    pub latency_ms: u64,
    /// Time until first upstream byte. `None` for buffered/non-stream replies.
    pub ttft_ms: Option<u64>,
    pub tokens_in: u64,
    pub tokens_out: u64,
    pub cache_read_tokens: u64,
    pub cache_write_tokens: u64,
    /// Resolved per-request uncached input. `None` marks an old persisted row that needs fallback.
    pub uncached_input_tokens: Option<u64>,
    /// Short upstream/hub failure reason for `status >= 400`; `None` on success.
    pub error: Option<String>,
    /// Caller signature (see `services::harness::client_signature`).
    pub client: Option<String>,
    /// The caller's validated `OpenCode` or Claude Code session ID.
    pub session_id: Option<String>,
    /// Salted worker key: the caller's worker id, else its Claude Code session. The same value
    /// `selection_events.worker` stores, so request rows join to selection events. `None` without either.
    pub worker: Option<String>,
    /// How the model was chosen: `smart-auto:<tier>`, `copilot-auto`, or `pinned`. `None` when not recorded.
    pub routed_by: Option<String>,
    /// Salted dispatch attempt key, the same value `selection_events.attempt` stores. `None` off a selection.
    pub attempt: Option<String>,
    /// The `snake_case` work role of a Smart Auto turn. `None` when the route has no role.
    pub role: Option<String>,
    /// Provider data policy attached to the profile that served this request.
    pub data_policy: Option<String>,
    /// Stable provider identity for the served profile.
    pub served_provider: Option<String>,
    /// Validated W3C trace context supplied by the caller.
    pub traceparent: Option<String>,
    /// Validated task identifier supplied by the caller.
    pub task_id: Option<String>,
    /// `peer` when another hub owns token and cost accounting.
    pub source: Option<String>,
}

impl StatsRegistry {
    pub fn record(&self, outcome: &RequestOutcome) {
        if is_hidden_failure(outcome.status, outcome.error.as_deref()) {
            return;
        }
        record_into(&self.by_profile, &outcome.profile, outcome, usize::MAX);
        record_into(
            &self.by_model,
            &outcome.model_key,
            outcome,
            STATS_MAX_MODEL_KEYS,
        );
        record_entry(&self.overall, outcome);
    }

    pub(crate) fn model_request_counts(&self) -> HashMap<String, u64> {
        self.by_model
            .iter()
            .map(|entry| {
                (
                    entry.key().clone(),
                    entry.value().requests.load(Ordering::Relaxed),
                )
            })
            .collect()
    }

    pub fn snapshot(&self, range: &str, persistent: bool) -> StatsSnapshot {
        let profiles = snapshot_map(&self.by_profile);
        let models = snapshot_map(&self.by_model);
        let overview = overview_from_entry(&self.overall);
        StatsSnapshot {
            range: range.to_string(),
            persistent,
            filterable: persistent,
            overview,
            profiles,
            models,
            pricing: crate::services::pricing::PricingMeta::default(),
            series_bucket: String::new(),
            series: Vec::new(),
        }
    }
}

/// Build a snapshot by folding individual request rows (store-backed filters).
pub fn snapshot_from_outcomes(
    outcomes: &[RequestOutcome],
    range: &str,
    persistent: bool,
) -> StatsSnapshot {
    let registry = StatsRegistry::default();
    for outcome in outcomes {
        registry.record(outcome);
    }
    registry.snapshot(range, persistent)
}

#[must_use]
pub fn series_bucket_for_range(range: &str) -> Option<(&'static str, u64)> {
    match range {
        "1d" => Some(("hour", SERIES_HOUR_MS)),
        "7d" | "30d" | "all" => Some(("day", SERIES_DAY_MS)),
        _ => None,
    }
}

/// Bucket outcomes by hour or day and model. Emits a full grid (zeros included)
/// so line charts do not skip empty intervals.
#[must_use]
pub fn series_from_outcomes(
    outcomes: &[RequestOutcome],
    bucket_ms: u64,
    since_ms: u64,
    until_ms: u64,
) -> Vec<SeriesPoint> {
    if bucket_ms == 0 {
        return Vec::new();
    }
    let counted: Vec<&RequestOutcome> = outcomes
        .iter()
        .filter(|row| !is_hidden_failure(row.status, row.error.as_deref()))
        .collect();
    let models: BTreeSet<String> = counted.iter().map(|row| row.model_key.clone()).collect();
    if models.is_empty() {
        return Vec::new();
    }
    let start = floor_bucket(since_ms, bucket_ms);
    let end = floor_bucket(until_ms.max(since_ms), bucket_ms);
    let mut totals: HashMap<(u64, String), SeriesPoint> = HashMap::new();
    let mut ts = start;
    while ts <= end {
        for key in &models {
            totals.insert(
                (ts, key.clone()),
                SeriesPoint {
                    ts_ms: ts,
                    key: key.clone(),
                    ..SeriesPoint::default()
                },
            );
        }
        ts = ts.saturating_add(bucket_ms);
        if ts == 0 {
            break;
        }
    }
    for outcome in counted {
        if outcome.ts_ms < since_ms || outcome.ts_ms > until_ms {
            continue;
        }
        let bucket = floor_bucket(outcome.ts_ms, bucket_ms);
        let Some(point) = totals.get_mut(&(bucket, outcome.model_key.clone())) else {
            continue;
        };
        if !is_keep_warm(outcome.client.as_deref()) {
            point.requests += 1;
        }
        point.tokens_in += outcome.tokens_in;
        point.tokens_out += outcome.tokens_out;
        point.cache_read_tokens += outcome.cache_read_tokens;
        point.cache_write_tokens += outcome.cache_write_tokens;
        point.uncached_input_tokens += uncached_input_for(outcome);
    }
    let mut series: Vec<SeriesPoint> = totals.into_values().collect();
    series.sort_by(|left, right| left.ts_ms.cmp(&right.ts_ms).then(left.key.cmp(&right.key)));
    series
}

fn floor_bucket(ts_ms: u64, bucket_ms: u64) -> u64 {
    (ts_ms / bucket_ms) * bucket_ms
}

fn record_into(map: &DashMap<String, EntryStats>, key: &str, outcome: &RequestOutcome, cap: usize) {
    let effective_key = if map.len() >= cap && !map.contains_key(key) {
        STATS_OVERFLOW_KEY
    } else {
        key
    };
    let entry = map.entry(effective_key.to_string()).or_default();
    record_entry(&entry, outcome);
}

fn record_entry(entry: &EntryStats, outcome: &RequestOutcome) {
    let keep_warm = is_keep_warm(outcome.client.as_deref());
    if !keep_warm {
        entry.requests.fetch_add(1, Ordering::Relaxed);
        if outcome.status >= 400 {
            entry.errors.fetch_add(1, Ordering::Relaxed);
        }
    }
    entry
        .tokens_in
        .fetch_add(outcome.tokens_in, Ordering::Relaxed);
    entry
        .tokens_out
        .fetch_add(outcome.tokens_out, Ordering::Relaxed);
    entry
        .cache_read_tokens
        .fetch_add(outcome.cache_read_tokens, Ordering::Relaxed);
    entry
        .cache_write_tokens
        .fetch_add(outcome.cache_write_tokens, Ordering::Relaxed);
    entry
        .uncached_input_tokens
        .fetch_add(uncached_input_for(outcome), Ordering::Relaxed);
    if keep_warm {
        return;
    }
    if let Ok(mut guard) = entry.latency_ms.lock() {
        let histogram = guard.get_or_insert_with(new_histogram);
        let _ = histogram.record(outcome.latency_ms.max(1));
    }
    if let Some(ttft) = outcome.ttft_ms
        && let Ok(mut guard) = entry.ttft_ms.lock()
    {
        let histogram = guard.get_or_insert_with(new_histogram);
        let _ = histogram.record(ttft.max(1));
    }
    if let Some(tps) = tokens_per_sec(outcome)
        && let Ok(mut guard) = entry.tokens_per_sec_x100.lock()
    {
        #[allow(
            clippy::cast_possible_truncation,
            clippy::cast_sign_loss,
            reason = "Clamped to 1..=1e9 on the same line"
        )]
        let centi = (tps * 100.0).round().clamp(1.0, 1_000_000_000.0) as u64;
        let histogram = guard.get_or_insert_with(new_tps_histogram);
        let _ = histogram.record(centi);
        entry
            .tokens_per_sec_sum_x100
            .fetch_add(centi, Ordering::Relaxed);
        entry.tokens_per_sec_samples.fetch_add(1, Ordering::Relaxed);
    }
}

/// Tokens generated per second during the "generation" window.
///
/// Streaming: wall time after the first token. Non-stream: full request latency.
#[must_use]
#[allow(
    clippy::cast_precision_loss,
    reason = "Throughput estimate; exact integer math not needed"
)]
pub fn tokens_per_sec(outcome: &RequestOutcome) -> Option<f64> {
    if outcome.tokens_out == 0 || outcome.latency_ms == 0 {
        return None;
    }
    let gen_ms = match outcome.ttft_ms {
        Some(ttft) if outcome.latency_ms > ttft => outcome.latency_ms - ttft,
        _ => outcome.latency_ms,
    };
    if gen_ms == 0 {
        return None;
    }
    Some(outcome.tokens_out as f64 * 1000.0 / gen_ms as f64)
}

#[allow(
    clippy::expect_used,
    reason = "The bounds are constants that Histogram accepts"
)]
fn new_histogram() -> Histogram<u64> {
    // 1ms..1h, 3 significant digits — a few KB per entry.
    Histogram::new_with_bounds(1, 3_600_000, 3).expect("static histogram bounds are valid")
}

#[allow(
    clippy::expect_used,
    reason = "The bounds are constants that Histogram accepts"
)]
fn new_tps_histogram() -> Histogram<u64> {
    // 0.01 tok/s .. 100_000 tok/s stored as centi-tps.
    Histogram::new_with_bounds(1, 10_000_000, 3).expect("static tps histogram bounds are valid")
}

fn snapshot_map(map: &DashMap<String, EntryStats>) -> Vec<EntrySnapshot> {
    let mut rows: Vec<EntrySnapshot> = map
        .iter()
        .map(|entry| entry_snapshot(entry.key(), entry.value()))
        .collect();
    rows.sort_by_key(|row| std::cmp::Reverse(row.requests));
    rows
}

fn entry_snapshot(key: &str, stats: &EntryStats) -> EntrySnapshot {
    let (p50_ms, p95_ms) = latency_percentiles(&stats.latency_ms);
    let (ttft_p50_ms, ttft_p95_ms) = latency_percentiles(&stats.ttft_ms);
    let (tokens_per_sec_p50, tokens_per_sec_avg) = tps_summary(stats);
    EntrySnapshot {
        key: key.to_string(),
        requests: stats.requests.load(Ordering::Relaxed),
        errors: stats.errors.load(Ordering::Relaxed),
        tokens_in: stats.tokens_in.load(Ordering::Relaxed),
        tokens_out: stats.tokens_out.load(Ordering::Relaxed),
        cache_read_tokens: stats.cache_read_tokens.load(Ordering::Relaxed),
        cache_write_tokens: stats.cache_write_tokens.load(Ordering::Relaxed),
        uncached_input_tokens: stats.uncached_input_tokens.load(Ordering::Relaxed),
        p50_ms,
        p95_ms,
        ttft_p50_ms,
        ttft_p95_ms,
        tokens_per_sec_p50,
        tokens_per_sec_avg,
        cost_usd: 0.0,
    }
}

#[allow(
    clippy::cast_precision_loss,
    reason = "Cache-hit % display; mantissa loss is fine"
)]
fn overview_from_entry(stats: &EntryStats) -> OverviewSnapshot {
    let snap = entry_snapshot("overview", stats);
    let uncached_in = snap.uncached_input_tokens;
    let cached_in = snap.cache_read_tokens;
    let total_in = uncached_in + cached_in;
    let cache_hit_rate_pct = if total_in == 0 {
        0.0
    } else {
        (cached_in as f64 / total_in as f64) * 100.0
    };
    OverviewSnapshot {
        requests: snap.requests,
        errors: snap.errors,
        tokens_in: snap.tokens_in,
        tokens_out: snap.tokens_out,
        cache_read_tokens: snap.cache_read_tokens,
        cache_write_tokens: snap.cache_write_tokens,
        cache_hit_rate_pct,
        p50_ms: snap.p50_ms,
        p95_ms: snap.p95_ms,
        ttft_p50_ms: snap.ttft_p50_ms,
        ttft_p95_ms: snap.ttft_p95_ms,
        tokens_per_sec_p50: snap.tokens_per_sec_p50,
        tokens_per_sec_avg: snap.tokens_per_sec_avg,
        cost_usd: 0.0,
        keep_warm: KeepWarmSummary::default(),
    }
}

#[must_use]
pub fn uncached_input_for(outcome: &RequestOutcome) -> u64 {
    outcome.uncached_input_tokens.unwrap_or_else(|| {
        split_cached_input_for(
            &outcome.model_key,
            outcome.tokens_in,
            outcome.cache_read_tokens,
            outcome.cache_write_tokens,
        )
        .0
    })
}

fn latency_percentiles(lock: &Mutex<Option<Histogram<u64>>>) -> (u64, u64) {
    match lock.lock() {
        Ok(guard) => guard.as_ref().map_or((0, 0), |h| {
            (h.value_at_quantile(0.5), h.value_at_quantile(0.95))
        }),
        Err(_) => (0, 0),
    }
}

#[allow(
    clippy::cast_precision_loss,
    reason = "Display averages from histogram centi-units"
)]
fn tps_summary(stats: &EntryStats) -> (f64, f64) {
    let p50 = match stats.tokens_per_sec_x100.lock() {
        Ok(guard) => guard
            .as_ref()
            .map_or(0.0, |h| h.value_at_quantile(0.5) as f64 / 100.0),
        Err(_) => 0.0,
    };
    let samples = stats.tokens_per_sec_samples.load(Ordering::Relaxed);
    let avg = if samples == 0 {
        0.0
    } else {
        stats.tokens_per_sec_sum_x100.load(Ordering::Relaxed) as f64 / (samples as f64 * 100.0)
    };
    (p50, avg)
}

/// Scrapes token usage out of a response tail — works for both plain JSON
/// bodies and the terminal SSE usage chunk, without full JSON parsing of
/// arbitrarily large streams.
pub fn scrape_usage(tail: &[u8]) -> ScrapedUsage {
    let text = String::from_utf8_lossy(tail);
    let Some(usage_pos) = text.rfind("\"usage\"") else {
        return ScrapedUsage::default();
    };
    let after = &text[usage_pos..];
    // Prefer OpenAI names; fall back to Anthropic names when present.
    let tokens_in = first_nonzero(
        extract_int(after, "\"prompt_tokens\""),
        extract_int(after, "\"input_tokens\""),
    );
    let tokens_out = first_nonzero(
        extract_int(after, "\"completion_tokens\""),
        extract_int(after, "\"output_tokens\""),
    );
    let cache_read_tokens = first_nonzero(
        extract_int(after, "\"cached_tokens\""),
        extract_int(after, "\"cache_read_input_tokens\""),
    );
    let cache_write_tokens = CACHE_WRITE_FIELDS
        .iter()
        .map(|field| extract_int(after, &format!("\"{field}\"")))
        .find(|&tokens| tokens > 0)
        .unwrap_or_else(|| {
            extract_int(after, "\"ephemeral_5m_input_tokens\"")
                + extract_int(after, "\"ephemeral_1h_input_tokens\"")
        });
    ScrapedUsage {
        tokens_in,
        tokens_out,
        cache_read_tokens,
        cache_write_tokens,
    }
}

/// Field names upstreams use for tokens written to the prompt cache, in priority order: Anthropic,
/// then the names `OpenAI`-compatible gateways put in the usage object or its `prompt_tokens_details`.
const CACHE_WRITE_FIELDS: [&str; 4] = [
    "cache_creation_input_tokens",
    "cache_write_tokens",
    "cache_creation_tokens",
    "cache_write_input_tokens",
];

/// Tokens written to the prompt cache in a parsed `usage` object. Reads the top level, then
/// `prompt_tokens_details` (chat) or `input_tokens_details` (Responses), then the Anthropic
/// `cache_creation` split by TTL.
#[must_use]
pub fn cache_write_in(usage: &serde_json::Value) -> u64 {
    let read = |scope: Option<&serde_json::Value>| {
        scope.and_then(|scope| {
            CACHE_WRITE_FIELDS
                .iter()
                .filter_map(|field| scope.get(field).and_then(serde_json::Value::as_u64))
                .find(|&tokens| tokens > 0)
        })
    };
    read(Some(usage))
        .or_else(|| read(usage.get("prompt_tokens_details")))
        .or_else(|| read(usage.get("input_tokens_details")))
        .unwrap_or_else(|| {
            let split = |field: &str| {
                usage
                    .pointer(&format!("/cache_creation/{field}"))
                    .and_then(serde_json::Value::as_u64)
                    .unwrap_or(0)
            };
            split("ephemeral_5m_input_tokens") + split("ephemeral_1h_input_tokens")
        })
}

fn first_nonzero(a: u64, b: u64) -> u64 {
    if a > 0 { a } else { b }
}

/// Labels a request's cache-write count. A reported write wins. Without one, a successful request
/// with uncached input gets that input as its estimate, labeled `UncachedInput`, so a reader never
/// mistakes the estimate for a measured write. Returns the source and the estimate (0 unless estimated).
#[must_use]
pub fn cache_write_label(
    outcome: &RequestOutcome,
) -> (crate::schemas::cache_write_source::CacheWriteSource, u64) {
    use crate::schemas::cache_write_source::CacheWriteSource;
    if outcome.cache_write_tokens > 0 {
        return (CacheWriteSource::Reported, 0);
    }
    if outcome.status >= crate::consts::ERROR_STATUS_MIN {
        return (CacheWriteSource::None, 0);
    }
    let (uncached, _) = split_cached_input(outcome.tokens_in, outcome.cache_read_tokens, 0);
    if uncached == 0 {
        (CacheWriteSource::None, 0)
    } else {
        (CacheWriteSource::UncachedInput, uncached)
    }
}

/// Scrapes a streamed body from its bounded head and tail. A non-zero tail field wins, and the
/// head fills fields only the first event reports, such as Anthropic `message_start` cache usage.
#[must_use]
pub fn scrape_stream_usage(head: &[u8], tail: &[u8]) -> ScrapedUsage {
    let from_tail = scrape_usage(tail);
    let from_head = scrape_usage(head);
    ScrapedUsage {
        tokens_in: first_nonzero(from_tail.tokens_in, from_head.tokens_in),
        tokens_out: first_nonzero(from_tail.tokens_out, from_head.tokens_out),
        cache_read_tokens: first_nonzero(from_tail.cache_read_tokens, from_head.cache_read_tokens),
        cache_write_tokens: first_nonzero(
            from_tail.cache_write_tokens,
            from_head.cache_write_tokens,
        ),
    }
}

fn extract_int(text: &str, field: &str) -> u64 {
    let Some(pos) = text.find(field) else {
        return 0;
    };
    text[pos + field.len()..]
        .chars()
        .skip_while(|c| *c == ':' || c.is_whitespace())
        .take_while(char::is_ascii_digit)
        .collect::<String>()
        .parse()
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keep_warm_ping_adds_tokens_but_not_requests() {
        let registry = StatsRegistry::default();
        registry.record(&outcome("copilot", "copilot/claude", 200));
        let mut ping = outcome("copilot", "copilot/claude", 200);
        ping.client = Some(crate::consts::KEEP_WARM_CLIENT.into());
        registry.record(&ping);

        let overview = registry.snapshot("1d", false).overview;
        assert_eq!(overview.requests, 1);
        assert_eq!(overview.cache_read_tokens, 8);
    }

    fn outcome(profile: &str, model: &str, status: u16) -> RequestOutcome {
        RequestOutcome {
            profile: profile.into(),
            model_key: model.into(),
            status,
            ts_ms: 0,
            latency_ms: 100,
            ttft_ms: Some(40),
            tokens_in: 10,
            tokens_out: 20,
            cache_read_tokens: 4,
            cache_write_tokens: 0,
            uncached_input_tokens: None,
            error: None,
            session_id: None,
            client: None,
            worker: None,
            routed_by: None,
            attempt: None,
            role: None,
            data_policy: None,
            served_provider: None,
            traceparent: None,
            task_id: None,
            source: None,
        }
    }

    #[test]
    fn series_from_outcomes_same_hour_sums_requests() {
        let hour = SERIES_HOUR_MS;
        let mut first = outcome("openai", "openai/gpt-4o", 200);
        first.ts_ms = hour + 10;
        first.tokens_in = 3;
        let mut second = outcome("openai", "openai/gpt-4o", 200);
        second.ts_ms = hour + 20;
        second.tokens_in = 7;
        let series = series_from_outcomes(&[first, second], hour, hour, hour + hour - 1);
        assert_eq!(series.len(), 1);
        assert_eq!(series[0].uncached_input_tokens, 6);
        assert_eq!(series[0].requests, 2);
        assert_eq!(series[0].tokens_in, 10);
        assert_eq!(series[0].ts_ms, hour);
    }

    #[test]
    fn series_from_outcomes_empty_hour_is_zero() {
        let hour = SERIES_HOUR_MS;
        let mut row = outcome("vllm", "vllm/qwen", 200);
        row.ts_ms = hour * 2 + 1;
        let series = series_from_outcomes(&[row], hour, hour, hour * 2 + 1);
        assert_eq!(series.len(), 2);
        assert_eq!(series[0].ts_ms, hour);
        assert_eq!(series[0].requests, 0);
        assert_eq!(series[1].ts_ms, hour * 2);
        assert_eq!(series[1].requests, 1);
    }

    #[test]
    fn failures_the_client_did_not_see_are_not_counted() {
        let registry = StatsRegistry::default();
        let mut rows = Vec::new();
        for (model, error) in [
            ("p/recovered", "HTTP 429; retried on the next fallback"),
            ("p/broke", "Insufficient balance"),
            ("p/quota", "Budget exceeded"),
            ("p/real", "boom"),
        ] {
            let mut row = outcome("p", model, 502);
            row.error = Some(error.into());
            registry.record(&row);
            rows.push(row);
        }

        let snapshot = registry.snapshot("live", false);
        assert_eq!(snapshot.overview.requests, 1);
        assert_eq!(snapshot.overview.errors, 1);
        assert_eq!(snapshot.overview.tokens_in, 10);
        assert_eq!(snapshot.models.len(), 1);
        assert_eq!(snapshot.models[0].key, "p/real");
        let series = series_from_outcomes(&rows, SERIES_HOUR_MS, 0, 0);
        assert_eq!(series.len(), 1);
        assert_eq!(series[0].requests, 1);
    }

    #[test]
    fn records_and_snapshots() {
        let registry = StatsRegistry::default();
        registry.record(&outcome("openai", "openai/gpt-4o", 200));
        registry.record(&outcome("openai", "openai/gpt-4o", 500));
        let snapshot = registry.snapshot("live", false);
        assert_eq!(snapshot.profiles[0].requests, 2);
        assert_eq!(snapshot.profiles[0].errors, 1);
        assert_eq!(snapshot.profiles[0].tokens_in, 20);
        assert_eq!(snapshot.profiles[0].cache_read_tokens, 8);
        assert!(snapshot.profiles[0].p50_ms >= 100);
        assert!(snapshot.profiles[0].ttft_p50_ms >= 40);
        assert!(snapshot.profiles[0].tokens_per_sec_avg > 0.0);
        assert_eq!(snapshot.overview.requests, 2);
    }

    #[test]
    fn caps_model_cardinality() {
        let registry = StatsRegistry::default();
        for i in 0..(STATS_MAX_MODEL_KEYS + 50) {
            registry.record(&outcome("p", &format!("p/model-{i}"), 200));
        }
        let snapshot = registry.snapshot("live", false);
        assert!(snapshot.models.len() <= STATS_MAX_MODEL_KEYS + 1);
        assert!(
            snapshot
                .models
                .iter()
                .any(|entry| entry.key == STATS_OVERFLOW_KEY)
        );
    }

    #[test]
    fn scrapes_json_usage() {
        let body =
            br#"{"id":"x","usage":{"prompt_tokens":12,"completion_tokens":34,"total_tokens":46}}"#;
        assert_eq!(
            scrape_usage(body),
            ScrapedUsage {
                tokens_in: 12,
                tokens_out: 34,
                ..ScrapedUsage::default()
            }
        );
    }

    #[test]
    fn scrapes_cache_tokens_openai_and_anthropic() {
        let openai = br#"{"usage":{"prompt_tokens":100,"completion_tokens":10,"prompt_tokens_details":{"cached_tokens":80}}}"#;
        assert_eq!(scrape_usage(openai).cache_read_tokens, 80);

        let anthropic = br#"{"usage":{"input_tokens":100,"output_tokens":10,"cache_read_input_tokens":60,"cache_creation_input_tokens":15}}"#;
        let scraped = scrape_usage(anthropic);
        assert_eq!(scraped.tokens_in, 100);
        assert_eq!(scraped.tokens_out, 10);
        assert_eq!(scraped.cache_read_tokens, 60);
        assert_eq!(scraped.cache_write_tokens, 15);
    }

    #[test]
    fn scrapes_sse_terminal_usage_chunk() {
        let body = b"data: {\"choices\":[]}\n\ndata: {\"choices\":[],\"usage\":{\"prompt_tokens\":7,\"completion_tokens\":9}}\n\ndata: [DONE]\n\n";
        assert_eq!(
            scrape_usage(body),
            ScrapedUsage {
                tokens_in: 7,
                tokens_out: 9,
                ..ScrapedUsage::default()
            }
        );
    }

    #[test]
    fn no_usage_yields_zero() {
        assert_eq!(scrape_usage(b"data: [DONE]"), ScrapedUsage::default());
    }

    #[test]
    fn scrape_stream_usage_fills_missing_tail_fields_from_head() {
        let head = br#"data: {"type":"message_start","message":{"usage":{"input_tokens":12,"cache_creation_input_tokens":30,"cache_read_input_tokens":900,"output_tokens":1}}}"#;
        let tail = br#"data: {"type":"message_delta","usage":{"output_tokens":4000}}"#;

        assert_eq!(
            scrape_stream_usage(head, tail),
            ScrapedUsage {
                tokens_in: 12,
                tokens_out: 4000,
                cache_read_tokens: 900,
                cache_write_tokens: 30,
            }
        );
        assert_eq!(scrape_stream_usage(b"", tail).cache_read_tokens, 0);
    }

    #[test]
    fn overview_cache_hit_rate_counts_mixed_provider_styles() {
        let registry = StatsRegistry::default();
        let mut openai = outcome("openai", "openai/gpt-4o", 200);
        openai.tokens_in = 1_000;
        openai.cache_read_tokens = 930;
        registry.record(&openai);
        let mut anthropic = outcome("anthropic", "anthropic/claude", 200);
        anthropic.tokens_in = 100;
        anthropic.cache_read_tokens = 500;
        anthropic.cache_write_tokens = 20;
        registry.record(&anthropic);

        let overview = registry.snapshot("live", false).overview;

        assert!((overview.cache_hit_rate_pct - 89.375).abs() < 1e-9);
    }

    #[test]
    fn overview_cache_hit_rate_counts_only_openai_cache_reads_as_subset() {
        let registry = StatsRegistry::default();
        let mut openai = outcome("openai", "openai/gpt-4o", 200);
        openai.tokens_in = 666_190_600;
        openai.cache_read_tokens = 621_296_104;
        registry.record(&openai);

        let overview = registry.snapshot("live", false).overview;

        let expected = 621_296_104.0 / 666_190_600.0 * 100.0;
        assert!((overview.cache_hit_rate_pct - expected).abs() < f64::EPSILON * 10.0);
    }

    #[test]
    fn overview_cache_hit_rate_is_zero_without_input() {
        let overview = StatsRegistry::default().snapshot("live", false).overview;
        assert!(overview.cache_hit_rate_pct.abs() < f64::EPSILON);
    }

    #[test]
    fn overview_cache_hit_rate_counts_separate_cache_reads() {
        let registry = StatsRegistry::default();
        let mut anthropic = outcome("anthropic", "anthropic/claude", 200);
        anthropic.tokens_in = 20;
        anthropic.cache_read_tokens = 80;
        registry.record(&anthropic);

        let overview = registry.snapshot("live", false).overview;

        assert!((overview.cache_hit_rate_pct - 80.0).abs() < 1e-9);
    }

    #[test]
    fn tokens_per_sec_uses_post_ttft_window() {
        let mut o = outcome("p", "p/m", 200);
        o.latency_ms = 140;
        o.ttft_ms = Some(40);
        o.tokens_out = 50;
        // 50 tokens in 100ms => 500 tok/s
        assert!((tokens_per_sec(&o).unwrap() - 500.0).abs() < 0.01);
    }

    #[test]
    fn long_ranges_bucket_by_day_and_live_has_no_series() {
        assert_eq!(
            series_bucket_for_range("1d").map(|(label, _)| label),
            Some("hour")
        );
        for range in ["7d", "30d", "all"] {
            assert_eq!(
                series_bucket_for_range(range).map(|(label, _)| label),
                Some("day")
            );
        }
        assert!(series_bucket_for_range("live").is_none());
    }

    #[test]
    fn scrapes_cache_writes_under_every_upstream_name() {
        for field in CACHE_WRITE_FIELDS {
            let body = format!(
                r#"{{"usage":{{"prompt_tokens":50,"completion_tokens":2,"prompt_tokens_details":{{"{field}":30}}}}}}"#
            );
            assert_eq!(
                scrape_usage(body.as_bytes()).cache_write_tokens,
                30,
                "{field}"
            );
        }
        let split = br#"{"usage":{"input_tokens":5,"cache_creation":{"ephemeral_5m_input_tokens":7,"ephemeral_1h_input_tokens":3}}}"#;
        assert_eq!(scrape_usage(split).cache_write_tokens, 10);
        let none = br#"{"usage":{"prompt_tokens":5}}"#;
        assert_eq!(scrape_usage(none).cache_write_tokens, 0);
    }

    #[test]
    fn cache_write_in_reads_top_level_details_and_ttl_split() {
        use serde_json::json;
        assert_eq!(
            cache_write_in(&json!({"cache_creation_input_tokens": 9})),
            9
        );
        assert_eq!(
            cache_write_in(&json!({"prompt_tokens_details": {"cache_write_tokens": 4}})),
            4
        );
        assert_eq!(
            cache_write_in(
                &json!({"cache_creation": {"ephemeral_5m_input_tokens": 2, "ephemeral_1h_input_tokens": 1}})
            ),
            3
        );
        assert_eq!(cache_write_in(&json!({"prompt_tokens": 1})), 0);
    }

    #[test]
    fn cache_write_in_reads_responses_input_details() {
        use serde_json::json;
        assert_eq!(
            cache_write_in(&json!({"input_tokens_details": {"cache_creation_input_tokens": 7}})),
            7
        );
    }

    #[test]
    fn cache_write_label_prefers_a_reported_write_then_labels_the_uncached_fallback() {
        use crate::schemas::cache_write_source::CacheWriteSource;
        let with = |status: u16, tokens_in: u64, read: u64, write: u64| RequestOutcome {
            status,
            tokens_in,
            cache_read_tokens: read,
            cache_write_tokens: write,
            ..RequestOutcome::default()
        };
        assert_eq!(
            cache_write_label(&with(200, 1_000, 900, 40)),
            (CacheWriteSource::Reported, 0)
        );
        assert_eq!(
            cache_write_label(&with(200, 1_000, 900, 0)),
            (CacheWriteSource::UncachedInput, 100)
        );
        // Anthropic-style rows report input without the cache reads.
        assert_eq!(
            cache_write_label(&with(200, 12, 900, 0)),
            (CacheWriteSource::UncachedInput, 12)
        );
        assert_eq!(
            cache_write_label(&with(200, 900, 900, 0)),
            (CacheWriteSource::None, 0)
        );
        assert_eq!(
            cache_write_label(&with(502, 1_000, 0, 0)),
            (CacheWriteSource::None, 0)
        );
    }
}
