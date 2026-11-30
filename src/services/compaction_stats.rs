use std::collections::{BTreeMap, HashMap};

use crate::schemas::compaction_stats::{
    CompactionCount, CompactionEvent, CompactionStats, CompactionTotals, CompactionTrigger,
};
use crate::services::store::Store;
use crate::utils::time::utc_iso8601;

const EVENT_LIMIT: usize = 100;
const COMPACTION_MIN_DROP_TOKENS: u64 = 10_000;
const COMPACTION_MIN_DROP_PERCENT: u64 = 30;
const LOST_MAX_REMAINDER_PERCENT: u64 = 5;
const UNKNOWN: &str = "unknown";

#[derive(Debug)]
struct RequestPoint {
    ts_ms: u64,
    model: String,
    profile: String,
    status: u16,
    tokens_in: u64,
    error: Option<String>,
    client: Option<String>,
    worker: Option<String>,
    stream_key: Option<String>,
    stream_label: Option<String>,
}

impl RequestPoint {
    fn stream(&self) -> String {
        self.stream_key.clone().unwrap_or_else(|| {
            format!(
                "{}/{}/{}",
                self.worker.as_deref().unwrap_or(UNKNOWN),
                self.profile,
                self.model
            )
        })
    }
}

pub fn list(
    store: &Store,
    range: &str,
    since_ms: u64,
    limits: impl Fn(&str, &str) -> Option<u64>,
) -> Result<CompactionStats, String> {
    let rows = load_requests(store, since_ms)?;
    let mut previous: HashMap<String, &RequestPoint> = HashMap::new();
    let mut overflow_since: HashMap<String, u64> = HashMap::new();
    let mut failed_summary_since: HashMap<String, u64> = HashMap::new();
    let mut events = Vec::new();

    for row in &rows {
        let stream = row.stream();
        if is_overflow(row) {
            overflow_since.insert(stream.clone(), row.ts_ms);
            continue;
        }
        if is_failed_summary(row) {
            failed_summary_since.insert(stream.clone(), row.ts_ms);
            continue;
        }
        if row.status >= 400 || row.tokens_in == 0 {
            continue;
        }
        if let Some(before) = previous.get(&stream)
            && is_compaction(before.tokens_in, row.tokens_in)
        {
            let overflow = overflow_since
                .get(&stream)
                .is_some_and(|ts| *ts > before.ts_ms && *ts < row.ts_ms);
            let failed_summary = failed_summary_since
                .get(&stream)
                .is_some_and(|ts| *ts > before.ts_ms && *ts < row.ts_ms);
            let served_window = limit_for(&limits, row);
            events.push(event(
                row,
                before,
                stream.clone(),
                served_window,
                overflow,
                failed_summary,
            ));
        }
        overflow_since.remove(&stream);
        failed_summary_since.remove(&stream);
        previous.insert(stream, row);
    }

    events.sort_by_key(|event| std::cmp::Reverse(event.ts_ms));
    let totals = totals(&events);
    events.truncate(EVENT_LIMIT);
    Ok(CompactionStats {
        range: range.to_owned(),
        events,
        totals,
    })
}

fn limit_for(limits: &impl Fn(&str, &str) -> Option<u64>, row: &RequestPoint) -> u64 {
    limits(&row.profile, &row.model).unwrap_or(0)
}

fn event(
    row: &RequestPoint,
    before: &RequestPoint,
    stream: String,
    served_window: u64,
    overflow: bool,
    failed_summary: bool,
) -> CompactionEvent {
    let remainder_percent = row.tokens_in.saturating_mul(100) / before.tokens_in.max(1);
    CompactionEvent {
        ts_ms: row.ts_ms,
        client: row.client.clone().unwrap_or_else(|| UNKNOWN.to_owned()),
        model: row.model.clone(),
        stream,
        previous_prompt_tokens: before.tokens_in,
        prompt_tokens: row.tokens_in,
        served_window,
        fill_percent: before
            .tokens_in
            .saturating_mul(100)
            .checked_div(served_window)
            .unwrap_or(0),
        trigger: if overflow {
            CompactionTrigger::Overflow
        } else {
            CompactionTrigger::Planned
        },
        lost: overflow || failed_summary || remainder_percent < LOST_MAX_REMAINDER_PERCENT,
    }
}

fn totals(events: &[CompactionEvent]) -> CompactionTotals {
    let mut result = CompactionTotals {
        overall: CompactionCount::default(),
        by_client: BTreeMap::new(),
        by_model: BTreeMap::new(),
        by_day: BTreeMap::new(),
    };
    for event in events {
        increment(&mut result.overall, event);
        increment(
            result.by_client.entry(event.client.clone()).or_default(),
            event,
        );
        increment(
            result.by_model.entry(event.model.clone()).or_default(),
            event,
        );
        increment(
            result.by_day.entry(utc_day(event.ts_ms)).or_default(),
            event,
        );
    }
    result
}

fn increment(count: &mut CompactionCount, event: &CompactionEvent) {
    count.total += 1;
    count.lost += u64::from(event.lost);
    count.overflow += u64::from(event.trigger == CompactionTrigger::Overflow);
}

fn utc_day(ts_ms: u64) -> String {
    utc_iso8601(ts_ms).get(..10).unwrap_or_default().to_owned()
}

fn is_compaction(previous: u64, current: u64) -> bool {
    let drop = previous.saturating_sub(current);
    drop >= COMPACTION_MIN_DROP_TOKENS && drop * 100 >= previous * COMPACTION_MIN_DROP_PERCENT
}

fn is_overflow(row: &RequestPoint) -> bool {
    row.status == 413
        || row
            .error
            .as_deref()
            .is_some_and(|error| error.contains("context_length_exceeded"))
}

fn is_failed_summary(row: &RequestPoint) -> bool {
    row.status >= 400
        && row
            .stream_label
            .as_deref()
            .is_some_and(|label| label == "compaction")
}

fn load_requests(store: &Store, since_ms: u64) -> Result<Vec<RequestPoint>, String> {
    let Store::Sqlite(conn) = store else {
        return Err("compaction stats need the sqlite store".into());
    };
    let guard = conn.lock().map_err(|_| "sqlite lock poisoned")?;
    let mut statement = guard
        .prepare(
            "SELECT r.ts_ms, r.model, r.profile, r.status, r.tokens_in, r.error,
                    r.client, r.worker, s.stream_key, s.stream_label
             FROM requests r
             LEFT JOIN request_shapes s ON s.request_id = r.id
             WHERE r.ts_ms >= ?1
             ORDER BY r.ts_ms, r.id",
        )
        .map_err(|error| error.to_string())?;
    statement
        .query_map([i64::try_from(since_ms).unwrap_or(i64::MAX)], |row| {
            Ok(RequestPoint {
                ts_ms: count(row.get(0)?),
                model: row.get(1)?,
                profile: row.get(2)?,
                status: u16::try_from(row.get::<_, i64>(3)?).unwrap_or(0),
                tokens_in: count(row.get(4)?),
                error: row.get(5)?,
                client: row.get(6)?,
                worker: row.get(7)?,
                stream_key: row.get(8)?,
                stream_label: row.get(9)?,
            })
        })
        .map_err(|error| error.to_string())?
        .collect::<Result<Vec<_>, _>>()
        .map_err(|error| error.to_string())
}

fn count(value: i64) -> u64 {
    u64::try_from(value).unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn detector_reuses_existing_thresholds() {
        assert!(is_compaction(40_000, 28_000));
        assert!(!is_compaction(40_000, 28_001));
        assert!(!is_compaction(20_000, 11_000));
    }

    #[test]
    fn event_loss_is_based_on_ratio_not_large_drop_alone() {
        let before = request(1_000, 40_000, "main");
        let after = request(2_000, 10_000, "main");
        let event = event(&after, &before, "main".into(), 100_000, false, false);

        assert!(!event.lost);
        assert_eq!(event.fill_percent, 40);
    }

    #[test]
    fn overflow_and_failed_summary_mark_loss() {
        let before = request(1_000, 50_000, "main");
        let after = request(2_000, 20_000, "main");

        assert!(event(&after, &before, "main".into(), 100_000, true, false).lost);
        assert!(event(&after, &before, "main".into(), 100_000, false, true).lost);
    }

    fn request(ts_ms: u64, tokens_in: u64, stream: &str) -> RequestPoint {
        RequestPoint {
            ts_ms,
            model: "model".into(),
            profile: "profile".into(),
            status: 200,
            tokens_in,
            error: None,
            client: Some("opencode".into()),
            worker: Some("worker".into()),
            stream_key: Some(stream.into()),
            stream_label: None,
        }
    }

    #[test]
    fn stream_isolation_uses_the_persisted_stream_key() {
        let main = request(1_000, 50_000, "main");
        let subagent = request(2_000, 5_000, "subagent");

        assert_ne!(main.stream(), subagent.stream());
    }

    #[test]
    fn fallback_stream_groups_shape_less_overflow_with_its_worker() {
        let mut before = request(1_000, 50_000, "main");
        before.stream_key = None;
        let mut overflow = request(2_000, 60_000, "main");
        overflow.stream_key = None;
        overflow.status = 413;

        assert_eq!(before.stream(), overflow.stream());
    }

    #[test]
    fn aggregate_keeps_all_totals_and_limits_events() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("compactions.db");
        let store = Store::open("sqlite", path.to_str()).unwrap();
        let Store::Sqlite(connection) = &store else {
            panic!("expected sqlite store");
        };
        {
            let guard = connection.lock().unwrap();
            for index in 0..120_i64 {
                let base = index * 4;
                insert_request(&guard, base, 50_000, 200, None, "main", None);
                if index == 50 {
                    insert_request(
                        &guard,
                        base + 1,
                        60_000,
                        413,
                        Some("context_length_exceeded"),
                        "main",
                        None,
                    );
                }
                insert_request(&guard, base + 2, 20_000, 200, None, "main", None);
                insert_request(&guard, base + 3, 55_000, 200, None, "main", None);
            }
        }

        let stats = list(&store, "7d", 0, |_, _| Some(100_000)).unwrap();

        assert_eq!(stats.totals.overall.total, 120);
        assert_eq!(stats.totals.overall.overflow, 1);
        assert_eq!(stats.totals.by_client["opencode"].total, 120);
        assert_eq!(stats.events.len(), 100);
        assert_eq!(stats.events.first().unwrap().ts_ms, 478);
        assert_eq!(stats.totals.by_day.len(), 1);
    }

    fn insert_request(
        connection: &rusqlite::Connection,
        ts_ms: i64,
        tokens_in: i64,
        status: i64,
        error: Option<&str>,
        stream: &str,
        stream_label: Option<&str>,
    ) {
        connection
            .execute(
                "INSERT INTO requests (ts_ms, model, profile, status, latency_ms, tokens_in, tokens_out, error, client, worker)
                 VALUES (?1, 'model', 'profile', ?2, 1, ?3, 1, ?4, 'opencode', 'worker')",
                rusqlite::params![ts_ms, status, tokens_in, error],
            )
            .unwrap();
        let id = connection.last_insert_rowid();
        connection
            .execute(
                "INSERT INTO request_shapes (request_id, system_chars, messages, turn_start, tool_count, tool_bytes,
                 mcp_tool_count, mcp_tool_bytes, image_count, stream_key, stream_label)
                 VALUES (?1, 0, 0, 0, 0, 0, 0, 0, 0, ?2, ?3)",
                rusqlite::params![id, stream, stream_label],
            )
            .unwrap();
    }
}
