use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{SystemTime, UNIX_EPOCH};

use crate::schemas::alias_record::AliasRecord;
use crate::schemas::api_key_record::ApiKeyRecord;
use crate::schemas::attempt_outcome::{AttemptOutcome, OutcomeCode, OutcomeSource};
use crate::schemas::cost_parts::CostParts;
use crate::schemas::errors_report::ErrorEntry;
use crate::schemas::insights::solver_verdict::SolverVerdict;
use crate::schemas::notification::{
    MuteOrigin, MuteScope, Notification, NotificationKind, NotificationMute, NotificationSeverity,
    NotificationStatus,
};
use crate::schemas::prompt_shape::PromptShape;
use crate::schemas::selection_event::SelectionEvent;
use crate::schemas::task_usage_report::TaskUsageReport;
use crate::schemas::usage_report::UsageReport;
use crate::schemas::usage_row::UsageRow;
use rusqlite::{Connection, OptionalExtension};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};

use crate::consts::{ERROR_STATUS_MIN, KEEP_WARM_CLIENT};
use crate::services::error_class::{counted_sql, is_hidden_failure};
use crate::services::error_signature::ErrorTally;
use crate::services::harness::is_keep_warm;
use crate::services::model_limits::{LimitSource, ModelLimit};
use crate::services::pricing::{PricingBook, apply_outcome_costs, outcome_cost_parts};
use crate::services::stats::{RequestOutcome, StatsSnapshot, snapshot_from_outcomes};

pub(crate) const DEFAULT_SQLITE_PATH: &str = "llm-hub.db";
const DEFAULT_JSON_PATH: &str = "llm-hub-stats.json";

#[derive(Debug)]
struct PreviousUsageReport {
    task_id: String,
    model: String,
    passed: bool,
}

impl PreviousUsageReport {
    fn differs_from(&self, report: &TaskUsageReport) -> bool {
        self.task_id != report.task_id || self.model != report.model || self.passed != report.passed
    }
}
const USAGE_RECENT_LIMIT: usize = 200;
/// Selection events kept by count; the oldest are dropped first.
/// Event count kept besides the age limit. A negative value means no count limit, so only the age limit applies.
pub const SELECTION_RETENTION_EVENTS: i64 = -1;
/// Selection events older than this are dropped on the next save.
const SELECTION_RETENTION_MS: u64 = 60 * MS_PER_DAY;
const MS_PER_DAY: u64 = 86_400_000;
/// The `install_settings` name that holds the salt of the scope keys.
const INSTALL_SALT_NAME: &str = "selection_salt";
/// Estimated prompt bytes per reported prompt token, for the tool share of a prompt.
const PROMPT_BYTES_PER_TOKEN: i64 = 4;

/// The directory that holds the store file. Files kept beside the store, such as the Smart Auto rules, live here.
#[must_use]
pub fn store_dir(store_path: Option<&str>) -> PathBuf {
    match Path::new(store_path.unwrap_or(DEFAULT_SQLITE_PATH)).parent() {
        Some(dir) if !dir.as_os_str().is_empty() => dir.to_path_buf(),
        _ => PathBuf::from("."),
    }
}

/// Durable store behind `LLM_HUB_PERSISTENT=true`. Sqlite keeps a full request
/// log; Json keeps a rolling recent window flushed on every write batch.
#[derive(Debug)]
pub enum Store {
    Sqlite(Mutex<Connection>),
    Json(Box<Mutex<JsonStore>>),
}

#[derive(Debug)]
pub struct JsonStore {
    path: PathBuf,
    state: JsonState,
}

#[derive(Debug, Serialize, Deserialize, Default)]
struct JsonState {
    totals: Totals,
    recent: Vec<UsageRow>,
    api_keys: Vec<ApiKeyRecord>,
    /// Short model alias names and their concrete targets. Absent from older files.
    #[serde(default)]
    aliases: Vec<AliasRecord>,
    /// Older files have no catalogs; without the default the whole file would fail to parse.
    #[serde(default)]
    model_catalogs: HashMap<String, Vec<Value>>,
    /// Profile -> upstream model id -> prompt limit. Absent from older files.
    #[serde(default)]
    model_limits: HashMap<String, HashMap<String, ModelLimit>>,
    /// Profile -> stored body fields its upstream rejects. Absent from older files.
    #[serde(default)]
    unsupported_body_fields: HashMap<String, Vec<String>>,
    /// Profile -> upstream models that refused image input. Absent from older files.
    #[serde(default)]
    vision_refusals: HashMap<String, Vec<String>>,
    /// Media fallback key -> the text made from that media. Absent from older files.
    #[serde(default)]
    media_texts: HashMap<String, String>,
    /// Smart Auto selection events, oldest first. Absent from older files.
    #[serde(default)]
    selection_events: Vec<SelectionEvent>,
    /// The salt behind the selection scope keys. Absent from older files.
    #[serde(default)]
    install_salt: Option<String>,
    /// Named install settings other than the salt. Absent from older files.
    #[serde(default)]
    install_settings: HashMap<String, String>,
    /// Notifications from every source, in save order. Absent from older files.
    #[serde(default)]
    notifications: Vec<Notification>,
    /// Mute rules made in the UI. Absent from older files.
    #[serde(default)]
    notification_mutes: Vec<NotificationMute>,
}

#[derive(Debug, Serialize, Deserialize, Default, Clone)]
struct Totals {
    #[serde(default)]
    classified_warnings: bool,
    #[serde(default)]
    classified_payments: bool,
    requests: u64,
    errors: u64,
    tokens_in: u64,
    tokens_out: u64,
    cache_read_tokens: u64,
    cache_write_tokens: u64,
    /// Failures counted in `requests` and `errors` that the client never saw. Usage totals subtract them.
    #[serde(default)]
    hidden_failures: u64,
}

/// Optional filters for store-backed stats aggregation.
#[derive(Debug, Clone, Default)]
pub struct StatsFilter {
    pub since_ms: Option<u64>,
    pub profile: Option<String>,
    pub model: Option<String>,
    /// Keeps requests whose `routed_by` starts with this text, for example `smart-auto`.
    pub routed_by_prefix: Option<String>,
    pub range_label: String,
}

/// One `(tier, role)` group of Smart Auto requests: its cost and the verified outcomes of its attempts.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct TierRoleRow {
    pub tier: String,
    pub role: String,
    pub requests: u64,
    pub cost_usd: f64,
    pub completed_attempts: u64,
    /// `None` when the group has no completed attempt.
    pub cost_per_completed_usd: Option<f64>,
    /// Verified outcome code to the number of the group's attempts that carry it.
    pub outcomes: BTreeMap<String, u64>,
}

#[derive(Default)]
struct TierRoleAcc {
    requests: u64,
    cost: CostParts,
    attempts: HashSet<String>,
}

/// The tier of a `smart-auto:<tier>` route, or `None` for any other route.
fn smart_auto_tier(routed_by: &str) -> Option<&str> {
    routed_by
        .strip_prefix("smart-auto:")
        .filter(|tier| !tier.is_empty())
}

/// Groups Smart Auto request rows by tier and role. A missing role groups as `unknown`.
/// `completed` holds the attempts with a completed solver event; `verdicts` maps an attempt to its outcome code.
pub(crate) fn group_tier_role(
    requests: &[RequestOutcome],
    cost_of: impl Fn(&RequestOutcome) -> CostParts,
    completed: &HashSet<String>,
    verdicts: &HashMap<String, String>,
) -> Vec<TierRoleRow> {
    let mut groups: BTreeMap<(&str, &str), TierRoleAcc> = BTreeMap::new();
    for request in requests
        .iter()
        .filter(|request| !is_hidden_failure(request.status, request.error.as_deref()))
    {
        let Some(tier) = request.routed_by.as_deref().and_then(smart_auto_tier) else {
            continue;
        };
        let role = request.role.as_deref().unwrap_or("unknown");
        let group = groups.entry((tier, role)).or_default();
        group.requests += 1;
        group.cost += cost_of(request);
        if let Some(attempt) = &request.attempt {
            group.attempts.insert(attempt.clone());
        }
    }
    groups
        .into_iter()
        .map(|((tier, role), group)| {
            let completed_attempts = group
                .attempts
                .iter()
                .filter(|attempt| completed.contains(*attempt))
                .count();
            let completed_attempts = u64::try_from(completed_attempts).unwrap_or(u64::MAX);
            let mut outcomes = BTreeMap::new();
            for attempt in &group.attempts {
                if let Some(code) = verdicts.get(attempt) {
                    *outcomes.entry(code.clone()).or_insert(0) += 1;
                }
            }
            let cost_usd = group.cost.total();
            #[allow(
                clippy::cast_precision_loss,
                reason = "attempt counts stay far below 2^52"
            )]
            let completed_count = completed_attempts as f64;
            TierRoleRow {
                tier: tier.into(),
                role: role.into(),
                requests: group.requests,
                cost_usd,
                completed_attempts,
                cost_per_completed_usd: (completed_attempts > 0)
                    .then(|| cost_usd / completed_count),
                outcomes,
            }
        })
        .collect()
}

impl Store {
    /// SQL condition that keeps user requests and drops keep-warm pings (NULL-safe).
    fn not_keep_warm_sql() -> String {
        format!("client IS NOT '{KEEP_WARM_CLIENT}'")
    }

    /// Only real failures share reason-wide marks. Warnings and retries keep their own row marks.
    fn resolved_ms_sql() -> &'static str {
        "COALESCE(requests.resolved_ms, (SELECT e.resolved_ms FROM error_resolutions e
            WHERE e.reason = COALESCE(requests.error, '') AND e.resolved_ms >= requests.ts_ms
            AND hub_class(requests.status, requests.error) = 'real'))"
    }

    /// Runs `ddl` unless `existing` already has the column `name`.
    fn add_missing_column(
        conn: &Connection,
        existing: &[String],
        name: &str,
        ddl: &str,
    ) -> Result<(), String> {
        if existing.iter().any(|col| col == name) {
            return Ok(());
        }
        conn.execute(ddl, [])
            .map_err(|e| format!("sqlite migrate add {name}: {e}"))?;
        Ok(())
    }

    /// The JSON text of a count map. Serializing a map of strings to counts cannot fail; the fallback is an empty object.
    fn json_text<T: Serialize>(value: &T) -> String {
        serde_json::to_string(value).unwrap_or_else(|_| "{}".to_owned())
    }

    /// kind: "sqlite" | "json". Unknown kinds error at startup.
    pub fn open(kind: &str, path: Option<&str>) -> Result<Store, String> {
        match kind {
            "sqlite" => Self::open_sqlite(path.unwrap_or(DEFAULT_SQLITE_PATH)),
            "json" => Ok(Self::open_json(path.unwrap_or(DEFAULT_JSON_PATH))),
            other => Err(format!(
                "unknown LLM_HUB_STORE: {other} (expected sqlite or json)"
            )),
        }
    }

    #[allow(clippy::too_many_lines, reason = "linear schema setup and migrations")]
    fn open_sqlite(path: &str) -> Result<Store, String> {
        let conn =
            Connection::open(path).map_err(|e| format!("cannot open sqlite at {path}: {e}"))?;
        crate::services::error_class::register_classifier(&conn).map_err(|e| e.to_string())?;
        // WAL with NORMAL syncing: a commit no longer waits for an fsync (about 1 s of fsyncs per open on a Mac). A crash can lose the last
        // few request rows, never corrupt the file; this store holds statistics and learned limits, not accounts.
        // Unit tests never sync: fsync stalls on a busy CI disk pushed SQLite tests from 30 ms past 1 s.
        let pragmas = if cfg!(test) {
            "PRAGMA journal_mode=WAL; PRAGMA synchronous=OFF;"
        } else {
            "PRAGMA journal_mode=WAL; PRAGMA synchronous=NORMAL;"
        };
        conn.execute_batch(pragmas)
            .map_err(|e| format!("cannot set sqlite pragmas at {path}: {e}"))?;
        conn.execute_batch(
            "CREATE TABLE IF NOT EXISTS requests (
                id INTEGER PRIMARY KEY AUTOINCREMENT,
                ts_ms INTEGER NOT NULL,
                model TEXT NOT NULL,
                profile TEXT NOT NULL,
                status INTEGER NOT NULL,
                latency_ms INTEGER NOT NULL,
                tokens_in INTEGER NOT NULL,
                tokens_out INTEGER NOT NULL,
                ttft_ms INTEGER,
                cache_read_tokens INTEGER NOT NULL DEFAULT 0,
                cache_write_tokens INTEGER NOT NULL DEFAULT 0,
                worker TEXT
            );
            CREATE INDEX IF NOT EXISTS idx_requests_ts ON requests(ts_ms);
            CREATE TABLE IF NOT EXISTS api_keys (
                name TEXT PRIMARY KEY,
                key_hash TEXT NOT NULL,
                masked TEXT NOT NULL,
                enabled INTEGER NOT NULL DEFAULT 1,
                created_ms INTEGER NOT NULL
            );
            CREATE TABLE IF NOT EXISTS aliases (
                name TEXT PRIMARY KEY,
                target TEXT NOT NULL,
                created_ms INTEGER NOT NULL,
                updated_ms INTEGER NOT NULL
            );
            CREATE TABLE IF NOT EXISTS model_catalogs (
                profile TEXT PRIMARY KEY,
                entries TEXT NOT NULL,
                updated_ms INTEGER NOT NULL
            );
            CREATE TABLE IF NOT EXISTS model_limits (
                profile TEXT NOT NULL,
                model TEXT NOT NULL,
                prompt_limit INTEGER NOT NULL,
                source TEXT NOT NULL,
                learned_at INTEGER NOT NULL,
                PRIMARY KEY (profile, model),
                CONSTRAINT ck_model_limits_source CHECK (source IN ('seeded', 'learned'))
            );
            CREATE TABLE IF NOT EXISTS unsupported_body_fields (
                profile TEXT NOT NULL,
                field TEXT NOT NULL,
                learned_at INTEGER NOT NULL,
                PRIMARY KEY (profile, field)
            );
            CREATE TABLE IF NOT EXISTS vision_refusals (
                profile TEXT NOT NULL,
                model TEXT NOT NULL,
                source TEXT NOT NULL,
                learned_at INTEGER NOT NULL,
                PRIMARY KEY (profile, model),
                CONSTRAINT ck_vision_refusals_source CHECK (source IN ('learned'))
            );
            CREATE TABLE IF NOT EXISTS media_texts (
                key TEXT PRIMARY KEY,
                kind TEXT NOT NULL,
                model TEXT NOT NULL,
                text TEXT NOT NULL,
                created_ms INTEGER NOT NULL,
                CONSTRAINT ck_media_texts_kind CHECK (kind IN ('image', 'audio', 'document'))
            );
            CREATE TABLE IF NOT EXISTS selection_events (
                seq INTEGER PRIMARY KEY,
                ts_ms INTEGER NOT NULL,
                event TEXT NOT NULL
            );
            CREATE INDEX IF NOT EXISTS idx_selection_events_ts ON selection_events(ts_ms);
            CREATE TABLE IF NOT EXISTS selection_texts (
                attempt TEXT PRIMARY KEY,
                ts_ms INTEGER NOT NULL,
                prompt TEXT NOT NULL DEFAULT '',
                answer TEXT NOT NULL DEFAULT ''
            );
            CREATE INDEX IF NOT EXISTS idx_selection_texts_ts ON selection_texts(ts_ms);
            CREATE TABLE IF NOT EXISTS attempt_outcomes (
                attempt TEXT PRIMARY KEY,
                worker TEXT,
                code TEXT NOT NULL,
                source TEXT NOT NULL,
                ts_ms INTEGER NOT NULL,
                CONSTRAINT ck_attempt_outcomes_code CHECK (code IN ('tests_passed', 'tests_failed', 'review_passed', 'review_rejected', 'user_accepted', 'user_corrected')),
                CONSTRAINT ck_attempt_outcomes_source CHECK (source IN ('heuristic', 'review', 'client'))
            );
            CREATE INDEX IF NOT EXISTS idx_attempt_outcomes_ts ON attempt_outcomes(ts_ms);
            CREATE TABLE IF NOT EXISTS task_model_outcomes (
                task_id TEXT NOT NULL,
                model TEXT NOT NULL,
                passed INTEGER NOT NULL DEFAULT 0,
                failed INTEGER NOT NULL DEFAULT 0,
                updated_ms INTEGER NOT NULL,
                PRIMARY KEY (task_id, model)
            );
            CREATE INDEX IF NOT EXISTS idx_task_model_outcomes_updated
                ON task_model_outcomes(updated_ms);
            CREATE TABLE IF NOT EXISTS task_usage_reports (
                id INTEGER PRIMARY KEY AUTOINCREMENT,
                trace_id TEXT,
                source TEXT NOT NULL,
                harness TEXT,
                provider TEXT,
                model TEXT NOT NULL,
                tokens_in INTEGER NOT NULL,
                tokens_out INTEGER NOT NULL,
                cost_usd REAL,
                duration_ms INTEGER NOT NULL,
                passed INTEGER NOT NULL,
                outcome TEXT NOT NULL,
                data_policy TEXT,
                task_id TEXT NOT NULL,
                updated_ms INTEGER NOT NULL,
                CONSTRAINT ck_task_usage_reports_source CHECK (source IN ('hub', 'native')),
                CONSTRAINT ck_task_usage_reports_outcome CHECK (outcome IN ('pass', 'fail')),
                CONSTRAINT ck_task_usage_reports_cost CHECK (cost_usd IS NULL OR cost_usd >= 0)
            );
            CREATE UNIQUE INDEX IF NOT EXISTS idx_task_usage_reports_trace
                ON task_usage_reports(trace_id) WHERE trace_id IS NOT NULL;
            CREATE INDEX IF NOT EXISTS idx_task_usage_reports_updated
                ON task_usage_reports(updated_ms);
            CREATE TABLE IF NOT EXISTS install_settings (
                name TEXT PRIMARY KEY,
                value TEXT NOT NULL
            );
            CREATE TABLE IF NOT EXISTS request_shapes (
                request_id INTEGER PRIMARY KEY,
                system_chars INTEGER NOT NULL,
                messages INTEGER NOT NULL,
                turn_start INTEGER NOT NULL,
                tool_count INTEGER NOT NULL,
                tool_bytes INTEGER NOT NULL,
                mcp_tool_count INTEGER NOT NULL,
                mcp_tool_bytes INTEGER NOT NULL,
                deferred_listing_chars INTEGER,
                skills_listing_chars INTEGER,
                claude_md_chars INTEGER,
                image_count INTEGER NOT NULL,
                project TEXT
            );
            CREATE TABLE IF NOT EXISTS quota_snapshots (
                ts_ms INTEGER NOT NULL,
                profile TEXT NOT NULL,
                quota TEXT NOT NULL,
                used REAL NOT NULL,
                entitlement REAL NOT NULL,
                used_usd REAL,
                limit_usd REAL,
                PRIMARY KEY (ts_ms, profile, quota)
            );
            CREATE TABLE IF NOT EXISTS notifications (
                id TEXT PRIMARY KEY,
                kind TEXT NOT NULL,
                source TEXT NOT NULL,
                severity TEXT NOT NULL,
                title TEXT NOT NULL,
                body TEXT NOT NULL,
                profile TEXT,
                model TEXT,
                rule TEXT,
                diff TEXT,
                actions TEXT NOT NULL,
                status TEXT NOT NULL,
                created_ms INTEGER NOT NULL,
                updated_ms INTEGER NOT NULL,
                result TEXT,
                muted INTEGER NOT NULL DEFAULT 0,
                CONSTRAINT ck_notifications_kind CHECK (kind IN ('proposal', 'guard', 'advisory', 'custom')),
                CONSTRAINT ck_notifications_severity CHECK (severity IN ('info', 'warning', 'critical')),
                CONSTRAINT ck_notifications_status CHECK (status IN ('pending', 'approved', 'dismissed', 'applied', 'failed'))
            );
            CREATE TABLE IF NOT EXISTS notification_mutes (
                id TEXT PRIMARY KEY,
                matcher TEXT NOT NULL,
                until_ms INTEGER,
                scope TEXT NOT NULL,
                note TEXT,
                origin TEXT NOT NULL,
                created_ms INTEGER NOT NULL,
                CONSTRAINT ck_notification_mutes_scope CHECK (scope IN ('all', 'sinks')),
                CONSTRAINT ck_notification_mutes_origin CHECK (origin IN ('env', 'ui'))
            );",
        )
        .map_err(|e| format!("sqlite schema init failed: {e}"))?;
        migrate_usage_report_cost(&conn)?;
        migrate_usage_report_source(&conn)?;
        migrate_requests_columns(&conn)?;
        migrate_request_shapes_columns(&conn)?;
        create_billing_view(&conn)?;
        Ok(Store::Sqlite(Mutex::new(conn)))
    }

    fn open_json(path: &str) -> Store {
        let path_buf = PathBuf::from(path);
        let mut state = match std::fs::read(&path_buf) {
            Ok(bytes) => serde_json::from_slice(&bytes).unwrap_or_default(),
            Err(_) => JsonState::default(),
        };
        if !state.totals.classified_payments {
            use crate::services::error_class::{ErrorClass, classify, classify_for_report};
            let mut hidden = state.totals.hidden_failures;
            for row in &state.recent {
                if is_keep_warm_row(row) || row.status < ERROR_STATUS_MIN {
                    continue;
                }
                let reason = row.error.as_deref();
                let previous = classify_for_report(reason, row.status, false);
                let already_hidden = match previous {
                    ErrorClass::Real => false,
                    ErrorClass::Recovered | ErrorClass::Entitlement => true,
                    _ => state.totals.classified_warnings,
                };
                let now_hidden = classify(reason, row.status) != ErrorClass::Real;
                if now_hidden != already_hidden {
                    hidden = if now_hidden {
                        hidden.saturating_add(1)
                    } else {
                        hidden.saturating_sub(1)
                    };
                }
            }
            state.totals.hidden_failures = hidden;
            state.totals.classified_warnings = true;
            state.totals.classified_payments = true;
        }
        Store::Json(Box::new(Mutex::new(JsonStore {
            path: path_buf,
            state,
        })))
    }

    /// Writes the request row and returns its id. The json store keeps no row ids and returns `None`.
    pub fn record(&self, outcome: &RequestOutcome) -> Result<Option<i64>, String> {
        self.record_with_reset(outcome, None)
    }

    pub(crate) fn record_with_reset(
        &self,
        outcome: &RequestOutcome,
        reset_ms: Option<u64>,
    ) -> Result<Option<i64>, String> {
        let (cache_write_source, uncached_input_tokens) =
            crate::services::stats::cache_write_label(outcome);
        let cache_uncached_input_tokens = crate::services::stats::uncached_input_for(outcome);
        let peer = outcome.source.as_deref() == Some("peer");
        let row = UsageRow {
            reset_ms,
            ts_ms: now_ms(),
            model: outcome.model_key.clone(),
            profile: outcome.profile.clone(),
            status: outcome.status,
            latency_ms: outcome.latency_ms,
            ttft_ms: outcome.ttft_ms,
            tokens_in: if peer { 0 } else { outcome.tokens_in },
            tokens_out: if peer { 0 } else { outcome.tokens_out },
            cache_read_tokens: if peer { 0 } else { outcome.cache_read_tokens },
            cache_write_tokens: if peer { 0 } else { outcome.cache_write_tokens },
            cache_write_source,
            uncached_input_tokens,
            cache_uncached_input_tokens: Some(cache_uncached_input_tokens),
            cost_usd: 0.0,
            error: outcome.error.clone(),
            client: outcome.client.clone(),
            session_id: outcome.session_id.clone(),
            worker: outcome.worker.clone(),
            data_policy: outcome.data_policy.clone(),
            served_provider: outcome.served_provider.clone(),
            source: outcome.source.clone(),
            hub_sha: Some(crate::consts::GIT_SHA.to_string()),
            hub_version: Some(crate::consts::VERSION.to_string()),
        };
        match self {
            Store::Sqlite(conn) => {
                let guard = conn.lock().map_err(|_| "sqlite lock poisoned")?;
                guard
                    .execute(
                        "INSERT INTO requests (
                            ts_ms, model, profile, status, latency_ms, tokens_in, tokens_out,
                            ttft_ms, cache_read_tokens, cache_write_tokens, error, client, session_id, worker,
                            routed_by, attempt, role, cache_write_source, uncached_input_tokens,
                            cache_uncached_input_tokens, traceparent, task_id, data_policy, served_provider, source, hub_sha, hub_version, reset_ms
                         ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, ?17, ?18, ?19, ?20, ?21, ?22, ?23, ?24, ?25, ?26, ?27, ?28)",
                        rusqlite::params![
                            db_i64(row.ts_ms),
                            row.model,
                            row.profile,
                            i64::from(row.status),
                            db_i64(row.latency_ms),
                            db_i64(row.tokens_in),
                            db_i64(row.tokens_out),
                            row.ttft_ms.map(db_i64),
                            db_i64(row.cache_read_tokens),
                            db_i64(row.cache_write_tokens),
                            row.error,
                            row.client,
                            row.session_id,
                            row.worker,
                            outcome.routed_by.as_deref(),
                            outcome.attempt.as_deref(),
                            outcome.role.as_deref(),
                            row.cache_write_source.as_str(),
                            db_i64(row.uncached_input_tokens),
                            row.cache_uncached_input_tokens.map(db_i64),
                            outcome.traceparent.as_deref(),
                            outcome.task_id.as_deref(),
                            row.data_policy,
                            row.served_provider,
                            row.source,
                            row.hub_sha,
                            row.hub_version,
                            row.reset_ms.map(db_i64),
                        ],
                    )
                    .map_err(|e| e.to_string())?;
                Ok(Some(guard.last_insert_rowid()))
            }
            Store::Json(store) => {
                let mut guard = store.lock().map_err(|_| "json store lock poisoned")?;
                if !is_keep_warm_row(&row) {
                    guard.state.totals.requests += 1;
                    if row.status >= ERROR_STATUS_MIN {
                        guard.state.totals.errors += 1;
                    }
                    if is_hidden_failure(row.status, row.error.as_deref()) {
                        guard.state.totals.hidden_failures += 1;
                    }
                }
                guard.state.totals.tokens_in += row.tokens_in;
                guard.state.totals.tokens_out += row.tokens_out;
                guard.state.totals.cache_read_tokens += row.cache_read_tokens;
                guard.state.totals.cache_write_tokens += row.cache_write_tokens;
                guard.state.recent.push(row);
                let overflow = guard.state.recent.len().saturating_sub(USAGE_RECENT_LIMIT);
                if overflow > 0 {
                    guard.state.recent.drain(..overflow);
                }
                guard.flush().map(|()| None)
            }
        }
    }

    /// Writes the prompt shape of the request row `request_id`. Only the sqlite store keeps shapes;
    /// the json store skips them.
    #[cfg(test)]
    pub fn record_shape(&self, request_id: i64, shape: &PromptShape) -> Result<(), String> {
        self.record_shape_with_evidence(request_id, shape, None)
    }

    pub(crate) fn record_shape_with_evidence(
        &self,
        request_id: i64,
        shape: &PromptShape,
        evidence: Option<&str>,
    ) -> Result<(), String> {
        let Store::Sqlite(conn) = self else {
            return Ok(());
        };
        let guard = conn.lock().map_err(|_| "sqlite lock poisoned")?;
        guard
            .execute(
                "INSERT INTO request_shapes (
                    request_id, system_chars, messages, turn_start, tool_count, tool_bytes,
                    mcp_tool_count, mcp_tool_bytes, deferred_listing_chars, skills_listing_chars,
                    claude_md_chars, image_count, project, stream_key, tool_result_bytes,
                    skill_body_chars, stream_label, response_evidence
                 ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, ?17, ?18)",
                rusqlite::params![
                    request_id,
                    db_i64(shape.system_chars),
                    db_i64(shape.messages),
                    i64::from(shape.turn_start),
                    db_i64(shape.tool_count),
                    db_i64(shape.tool_bytes),
                    db_i64(shape.mcp_tool_count),
                    db_i64(shape.mcp_tool_bytes),
                    shape.deferred_listing_chars.map(db_i64),
                    shape.skills_listing_chars.map(db_i64),
                    shape.claude_md_chars.map(db_i64),
                    db_i64(shape.image_count),
                    shape.project.as_deref(),
                    shape.stream_key.as_deref(),
                    Self::json_text(&shape.tool_result_bytes),
                    Self::json_text(&shape.skill_body_chars),
                    shape.stream_label.as_deref(),
                    evidence,
                ],
            )
            .map_err(|e| e.to_string())?;
        Self::assign_fallback_session(&guard, request_id, shape.stream_key.as_deref())
    }

    /// Gives a request with no worker a fallback session key. It reuses the key of the newest
    /// request with the same client and stream key within `FALLBACK_SESSION_GAP_MS`, else starts one.
    fn assign_fallback_session(
        conn: &Connection,
        request_id: i64,
        stream_key: Option<&str>,
    ) -> Result<(), String> {
        let row = conn
            .query_row(
                "SELECT ts_ms, client, worker FROM requests WHERE id = ?1",
                [request_id],
                |r| {
                    Ok((
                        r.get::<_, i64>(0)?,
                        r.get::<_, Option<String>>(1)?,
                        r.get::<_, Option<String>>(2)?,
                    ))
                },
            )
            .optional()
            .map_err(|e| e.to_string())?;
        let Some((ts_ms, client, None)) = row else {
            return Ok(());
        };
        let earliest = ts_ms.saturating_sub(db_i64(FALLBACK_SESSION_GAP_MS));
        let reused = conn
            .query_row(
                "SELECT r.fallback_session FROM requests r
                 JOIN request_shapes s ON s.request_id = r.id
                 WHERE r.worker IS NULL AND r.fallback_session IS NOT NULL AND r.id <> ?1
                   AND r.client IS ?2 AND s.stream_key IS ?3 AND r.ts_ms >= ?4
                 ORDER BY r.ts_ms DESC, r.id DESC LIMIT 1",
                rusqlite::params![request_id, client, stream_key, earliest],
                |r| r.get::<_, String>(0),
            )
            .optional()
            .map_err(|e| e.to_string())?;
        let key = reused.unwrap_or_else(|| {
            let seed = format!(
                "{}|{}|{ts_ms}",
                client.as_deref().unwrap_or(""),
                stream_key.unwrap_or("")
            );
            format!("fb-{}", &hash_key(&seed)[..16])
        });
        conn.execute(
            "UPDATE requests SET fallback_session = ?1 WHERE id = ?2",
            rusqlite::params![key, request_id],
        )
        .map_err(|e| e.to_string())?;
        Ok(())
    }

    pub fn usage(&self) -> Result<UsageReport, String> {
        match self {
            Store::Sqlite(conn) => {
                let guard = conn.lock().map_err(|_| "sqlite lock poisoned")?;
                let (total_requests, total_errors, total_tokens_in, total_tokens_out) = guard
                    .query_row(
                        &format!(
                            "SELECT COALESCE(SUM(CASE WHEN {NOT_KEEP_WARM} THEN 1 ELSE 0 END), 0),
                                    COALESCE(SUM(CASE WHEN {NOT_KEEP_WARM} AND status >= 400 THEN 1 ELSE 0 END), 0),
                                    COALESCE(SUM(CASE WHEN source != 'peer' OR source IS NULL THEN tokens_in ELSE 0 END), 0),
                            COALESCE(SUM(CASE WHEN source != 'peer' OR source IS NULL THEN tokens_out ELSE 0 END), 0)
                             FROM requests WHERE {COUNTED}",
                            NOT_KEEP_WARM = Self::not_keep_warm_sql(),
                            COUNTED = counted_sql()
                        ),
                        [],
                        |r| {
                            Ok((
                                db_u64(r.get::<_, i64>(0)?),
                                db_u64(r.get::<_, i64>(1)?),
                                db_u64(r.get::<_, i64>(2)?),
                                db_u64(r.get::<_, i64>(3)?),
                            ))
                        },
                    )
                    .map_err(|e| e.to_string())?;
                let mut stmt = guard
                    .prepare(&format!(
                        "SELECT ts_ms, model, profile, status, latency_ms, tokens_in, tokens_out,
                                ttft_ms, cache_read_tokens, cache_write_tokens, error, client, session_id, worker,
                                cache_write_source, uncached_input_tokens, data_policy, served_provider, source, hub_sha, hub_version, reset_ms
                         FROM requests WHERE {} ORDER BY id DESC LIMIT ?1",
                        Self::not_keep_warm_sql()
                    ))
                    .map_err(|e| e.to_string())?;
                let limit = i64::try_from(USAGE_RECENT_LIMIT).unwrap_or(i64::MAX);
                let recent = stmt
                    .query_map([limit], map_usage_row)
                    .map_err(|e| e.to_string())?
                    .filter_map(Result::ok)
                    .collect();
                Ok(UsageReport {
                    total_requests,
                    total_errors,
                    total_tokens_in,
                    total_tokens_out,
                    recent,
                })
            }
            Store::Json(store) => {
                let guard = store.lock().map_err(|_| "json store lock poisoned")?;
                let totals = guard.state.totals.clone();
                Ok(UsageReport {
                    total_requests: totals.requests.saturating_sub(totals.hidden_failures),
                    total_errors: totals.errors.saturating_sub(totals.hidden_failures),
                    total_tokens_in: totals.tokens_in,
                    total_tokens_out: totals.tokens_out,
                    recent: guard
                        .state
                        .recent
                        .iter()
                        .rev()
                        .filter(|row| !is_keep_warm_row(row))
                        .cloned()
                        .collect(),
                })
            }
        }
    }

    /// Failed requests (`status >= 400`) newest first, optional `since_ms` window.
    pub fn errors(&self, since_ms: Option<u64>) -> Result<(u64, Vec<ErrorEntry>), String> {
        self.filtered_errors(since_ms, &[])
    }

    /// Keep the raw total, but select the requested classes before limiting recent detail.
    pub fn filtered_errors(
        &self,
        since_ms: Option<u64>,
        classes: &[crate::services::error_class::ErrorClass],
    ) -> Result<(u64, Vec<ErrorEntry>), String> {
        match self {
            Store::Sqlite(conn) => {
                let guard = conn.lock().map_err(|_| "sqlite lock poisoned")?;
                let mut count_sql = format!(
                    "SELECT COUNT(*) FROM requests WHERE status >= {ERROR_STATUS_MIN} AND {}",
                    Self::not_keep_warm_sql()
                );
                let mut params: Vec<rusqlite::types::Value> = Vec::new();
                if let Some(since) = since_ms {
                    count_sql.push_str(" AND ts_ms >= ?");
                    params.push(rusqlite::types::Value::Integer(db_i64(since)));
                }
                let total_errors = guard
                    .query_row(&count_sql, rusqlite::params_from_iter(params.iter()), |r| {
                        Ok(db_u64(r.get::<_, i64>(0)?))
                    })
                    .map_err(|e| e.to_string())?;
                let mut list_sql = format!(
                    "SELECT ts_ms, model, profile, status, latency_ms, tokens_in, tokens_out,
                            ttft_ms, cache_read_tokens, cache_write_tokens, error, client, session_id, worker,
                            cache_write_source, uncached_input_tokens, data_policy, served_provider, source, hub_sha, hub_version, id, {}, reset_ms
                     FROM requests WHERE status >= {ERROR_STATUS_MIN} AND {}",
                    Self::resolved_ms_sql(),
                    Self::not_keep_warm_sql()
                );
                if since_ms.is_some() {
                    list_sql.push_str(" AND ts_ms >= ?");
                }
                if !classes.is_empty() {
                    let labels = classes
                        .iter()
                        .map(|class| format!("'{}'", class.label()))
                        .collect::<Vec<_>>()
                        .join(",");
                    list_sql.push_str(" AND hub_class(status,error) IN (");
                    list_sql.push_str(&labels);
                    list_sql.push(')');
                }
                list_sql.push_str(" ORDER BY id DESC LIMIT ?");
                let mut list_params: Vec<rusqlite::types::Value> = Vec::new();
                if let Some(since) = since_ms {
                    list_params.push(rusqlite::types::Value::Integer(db_i64(since)));
                }
                list_params.push(rusqlite::types::Value::Integer(
                    i64::try_from(USAGE_RECENT_LIMIT).unwrap_or(i64::MAX),
                ));
                let mut stmt = guard.prepare(&list_sql).map_err(|e| e.to_string())?;
                let recent = stmt
                    .query_map(rusqlite::params_from_iter(list_params), |r| {
                        Ok(ErrorEntry::new(
                            Some(r.get(21)?),
                            r.get::<_, Option<i64>>(22)?.map(db_u64),
                            map_usage_row(r)?,
                        ))
                    })
                    .map_err(|e| e.to_string())?
                    .filter_map(Result::ok)
                    .collect();
                Ok((total_errors, recent))
            }
            Store::Json(store) => {
                let guard = store.lock().map_err(|_| "json store lock poisoned")?;
                let recent: Vec<ErrorEntry> = guard
                    .state
                    .recent
                    .iter()
                    .rev()
                    .filter(|row| {
                        row.status >= ERROR_STATUS_MIN
                            && !is_keep_warm_row(row)
                            && since_ms.is_none_or(|since| row.ts_ms >= since)
                    })
                    .cloned()
                    .map(|row| ErrorEntry::new(None, None, row))
                    .collect();
                let total_errors = if since_ms.is_none() {
                    guard.state.totals.errors
                } else {
                    u64::try_from(recent.len()).unwrap_or(u64::MAX)
                };
                let recent = recent
                    .into_iter()
                    .filter(|entry| classes.is_empty() || classes.contains(&entry.class))
                    .collect();
                Ok((total_errors, recent))
            }
        }
    }

    /// Count of failed rows in the window that are marked solved.
    #[cfg(test)]
    pub fn solved_error_count(&self, since_ms: Option<u64>) -> Result<u64, String> {
        match self {
            Store::Sqlite(conn) => {
                let guard = conn.lock().map_err(|_| "sqlite lock poisoned")?;
                let mut sql = format!(
                    "SELECT COUNT(*) FROM requests WHERE status >= {ERROR_STATUS_MIN}
                     AND {} IS NOT NULL AND {}",
                    Self::resolved_ms_sql(),
                    Self::not_keep_warm_sql()
                );
                let mut params: Vec<rusqlite::types::Value> = Vec::new();
                if let Some(since) = since_ms {
                    sql.push_str(" AND ts_ms >= ?");
                    params.push(rusqlite::types::Value::Integer(db_i64(since)));
                }
                guard
                    .query_row(&sql, rusqlite::params_from_iter(params.iter()), |r| {
                        Ok(db_u64(r.get::<_, i64>(0)?))
                    })
                    .map_err(|e| e.to_string())
            }
            Store::Json(_) => Ok(0),
        }
    }

    /// Failed rows in the window counted per exact reason, status, model and profile.
    /// The JSON store tallies its in-memory recent rows, all open.
    pub fn error_tallies(&self, since_ms: Option<u64>) -> Result<Vec<ErrorTally>, String> {
        match self {
            Store::Sqlite(conn) => {
                let guard = conn.lock().map_err(|_| "sqlite lock poisoned")?;
                let mut sql = format!(
                    "SELECT error, status, model, profile, COUNT(*),
                            SUM(CASE WHEN {} IS NULL THEN 1 ELSE 0 END), MIN(ts_ms), MAX(ts_ms), reset_ms
                     FROM requests WHERE status >= {ERROR_STATUS_MIN} AND {}",
                    Self::resolved_ms_sql(),
                    Self::not_keep_warm_sql()
                );
                let mut params: Vec<rusqlite::types::Value> = Vec::new();
                if let Some(since) = since_ms {
                    sql.push_str(" AND ts_ms >= ?");
                    params.push(rusqlite::types::Value::Integer(db_i64(since)));
                }
                sql.push_str(" GROUP BY error, status, model, profile, reset_ms");
                let mut stmt = guard.prepare(&sql).map_err(|e| e.to_string())?;
                let rows = stmt
                    .query_map(rusqlite::params_from_iter(params.iter()), |r| {
                        Ok(ErrorTally {
                            reset_ms: r.get::<_, Option<i64>>(8)?.map(db_u64),
                            error: r.get(0)?,
                            status: u16::try_from(r.get::<_, i64>(1)?).unwrap_or(0),
                            model: r.get(2)?,
                            profile: r.get(3)?,
                            count: db_u64(r.get(4)?),
                            open: db_u64(r.get(5)?),
                            first_ts_ms: db_u64(r.get(6)?),
                            last_ts_ms: db_u64(r.get(7)?),
                        })
                    })
                    .map_err(|e| e.to_string())?
                    .collect::<Result<Vec<_>, _>>()
                    .map_err(|e| e.to_string())?;
                Ok(rows)
            }
            Store::Json(_) => {
                let (_, recent) = self.errors(since_ms)?;
                Ok(recent
                    .into_iter()
                    .map(|entry| ErrorTally {
                        reset_ms: entry.row.reset_ms,
                        error: entry.row.error,
                        status: entry.row.status,
                        model: entry.row.model,
                        profile: entry.row.profile,
                        count: 1,
                        open: 1,
                        first_ts_ms: entry.row.ts_ms,
                        last_ts_ms: entry.row.ts_ms,
                    })
                    .collect())
            }
        }
    }

    /// Id, reason and status of failed rows in the window that are open (`solved == false`)
    /// or solved (`solved == true`). Only the `SQLite` store keeps row ids.
    pub fn error_reasons(
        &self,
        since_ms: Option<u64>,
        solved: bool,
    ) -> Result<Vec<(i64, Option<String>, u16)>, String> {
        match self {
            Store::Sqlite(conn) => {
                let guard = conn.lock().map_err(|_| "sqlite lock poisoned")?;
                let mut sql = format!(
                    "SELECT id, error, status FROM requests WHERE status >= {ERROR_STATUS_MIN}
                     AND {} IS {} NULL AND {}",
                    Self::resolved_ms_sql(),
                    if solved { "NOT" } else { "" },
                    Self::not_keep_warm_sql()
                );
                let mut params: Vec<rusqlite::types::Value> = Vec::new();
                if let Some(since) = since_ms {
                    sql.push_str(" AND ts_ms >= ?");
                    params.push(rusqlite::types::Value::Integer(db_i64(since)));
                }
                let mut stmt = guard.prepare(&sql).map_err(|e| e.to_string())?;
                let rows = stmt
                    .query_map(rusqlite::params_from_iter(params.iter()), |r| {
                        Ok((
                            r.get(0)?,
                            r.get(1)?,
                            u16::try_from(r.get::<_, i64>(2)?).unwrap_or(0),
                        ))
                    })
                    .map_err(|e| e.to_string())?
                    .collect::<Result<Vec<_>, _>>()
                    .map_err(|e| e.to_string())?;
                Ok(rows)
            }
            Store::Json(_) => Err("error resolution needs the SQLite store".into()),
        }
    }

    /// Sets or clears `resolved_ms` on failed rows by id. Returns rows updated.
    /// Only the `SQLite` store keeps row ids, so the JSON store refuses.
    pub fn set_errors_resolved(
        &self,
        ids: &[i64],
        resolved_ms: Option<u64>,
    ) -> Result<u64, String> {
        match self {
            Store::Sqlite(conn) => {
                let conn_guard = conn.lock().map_err(|_| "sqlite lock poisoned")?;
                // One transaction, so solving a large group commits once.
                let guard = conn_guard
                    .unchecked_transaction()
                    .map_err(|e| e.to_string())?;
                let value = resolved_ms.map(|ms| rusqlite::types::Value::Integer(db_i64(ms)));
                let mut updated = 0_u64;
                let mut stmt = guard
                    .prepare(&format!(
                        "UPDATE requests SET resolved_ms = ?1
                         WHERE id = ?2 AND status >= {ERROR_STATUS_MIN}"
                    ))
                    .map_err(|e| e.to_string())?;
                for id in ids {
                    let changed = stmt
                        .execute(rusqlite::params![value.clone(), id])
                        .map_err(|e| e.to_string())?;
                    updated += u64::try_from(changed).unwrap_or(0);
                    match resolved_ms {
                        Some(ms) => {
                            guard
                                .execute(
                                    "INSERT INTO error_resolutions (reason, resolved_ms)
                                     SELECT COALESCE(error, ''), ?1 FROM requests
                                     WHERE id = ?2 AND status >= 400
                                     AND hub_class(status, error) = 'real'
                                     ON CONFLICT(reason) DO UPDATE SET resolved_ms = excluded.resolved_ms",
                                    rusqlite::params![db_i64(ms), id],
                                )
                                .map_err(|e| e.to_string())?;
                        }
                        None => {
                            guard
                                .execute(
                                    "DELETE FROM error_resolutions WHERE reason IN
                                     (SELECT COALESCE(error, '') FROM requests WHERE id = ?1 AND status >= 400
                                      AND hub_class(status, error) = 'real')",
                                    rusqlite::params![id],
                                )
                                .map_err(|e| e.to_string())?;
                        }
                    }
                }
                drop(stmt);
                guard.commit().map_err(|e| e.to_string())?;
                Ok(updated)
            }
            Store::Json(_) => Err("error resolution needs the SQLite store".into()),
        }
    }

    pub(crate) fn model_request_counts(
        &self,
        since_ms: u64,
    ) -> Result<HashMap<String, u64>, String> {
        match self {
            Store::Sqlite(conn) => {
                let guard = conn.lock().map_err(|_| "sqlite lock poisoned")?;
                let mut stmt = guard
                    .prepare(&format!(
                        "SELECT model, COUNT(*) FROM requests WHERE ts_ms >= ? AND {} AND {} GROUP BY model",
                        Self::not_keep_warm_sql(),
                        counted_sql()
                    ))
                    .map_err(|error| error.to_string())?;
                let rows = stmt
                    .query_map([db_i64(since_ms)], |row| {
                        Ok((row.get::<_, String>(0)?, db_u64(row.get::<_, i64>(1)?)))
                    })
                    .map_err(|error| error.to_string())?;
                rows.collect::<Result<HashMap<_, _>, _>>()
                    .map_err(|error| error.to_string())
            }
            Store::Json(store) => {
                let guard = store.lock().map_err(|_| "json store lock poisoned")?;
                let mut counts = HashMap::new();
                for row in guard.state.recent.iter().filter(|row| {
                    row.ts_ms >= since_ms
                        && !is_keep_warm_row(row)
                        && !is_hidden_failure(row.status, row.error.as_deref())
                }) {
                    *counts.entry(row.model.clone()).or_insert(0) += 1;
                }
                Ok(counts)
            }
        }
    }

    /// Aggregate filtered request history into the same shape as live stats.
    pub fn stats(&self, filter: &StatsFilter, book: &PricingBook) -> Result<StatsSnapshot, String> {
        let outcomes = self.filtered_outcomes(filter)?;
        let mut snapshot = snapshot_from_outcomes(&outcomes, &filter.range_label, true);
        if let Some((label, bucket_ms)) =
            crate::services::stats::series_bucket_for_range(&filter.range_label)
        {
            let until_ms = now_ms();
            let since_ms = filter
                .since_ms
                .unwrap_or_else(|| outcomes.first().map_or(until_ms, |row| row.ts_ms));
            snapshot.series_bucket = label.into();
            snapshot.series = crate::services::stats::series_from_outcomes(
                &outcomes, bucket_ms, since_ms, until_ms,
            );
        }
        apply_outcome_costs(&mut snapshot, &outcomes, book);
        Ok(snapshot)
    }

    /// Smart Auto requests grouped by tier and role, with their cost and verified attempt outcomes.
    /// The json store keeps no attempts, so it returns no rows.
    pub fn by_tier_role(
        &self,
        filter: &StatsFilter,
        book: &PricingBook,
    ) -> Result<Vec<TierRoleRow>, String> {
        match self {
            Store::Sqlite(conn) => {
                let requests = self.filtered_outcomes(filter)?;
                let since_ms = db_i64(filter.since_ms.unwrap_or(0));
                let guard = conn.lock().map_err(|_| "sqlite lock poisoned")?;
                let completed: HashSet<String> = {
                    let mut stmt = guard
                        .prepare(
                            "SELECT DISTINCT json_extract(event, '$.attempt') FROM selection_events
                             WHERE ts_ms >= ?1
                               AND json_extract(event, '$.state') = 'completed'
                               AND json_extract(event, '$.stage') = 'solver'
                               AND json_extract(event, '$.attempt') IS NOT NULL",
                        )
                        .map_err(|e| e.to_string())?;
                    let rows = stmt
                        .query_map([since_ms], |r| r.get::<_, String>(0))
                        .map_err(|e| e.to_string())?;
                    rows.filter_map(Result::ok).collect()
                };
                let verdicts: HashMap<String, String> = {
                    let mut stmt = guard
                        .prepare("SELECT attempt, code FROM attempt_outcomes WHERE ts_ms >= ?1")
                        .map_err(|e| e.to_string())?;
                    let rows = stmt
                        .query_map([since_ms], |r| {
                            Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
                        })
                        .map_err(|e| e.to_string())?;
                    rows.filter_map(Result::ok).collect()
                };
                Ok(group_tier_role(
                    &requests,
                    |request| outcome_cost_parts(book, request),
                    &completed,
                    &verdicts,
                ))
            }
            Store::Json(_) => Ok(Vec::new()),
        }
    }

    /// The measured spend in USD per profile of every request at or after `since_ms`.
    /// The store keeps no cost, so `book` prices each request at its own tier, keep-warm pings included.
    pub fn month_spend_usd(
        &self,
        since_ms: u64,
        book: &PricingBook,
    ) -> Result<HashMap<String, f64>, String> {
        let outcomes = self.filtered_outcomes(&StatsFilter {
            since_ms: Some(since_ms),
            profile: None,
            model: None,
            routed_by_prefix: None,
            range_label: String::new(),
        })?;
        let mut spend: HashMap<String, f64> = HashMap::new();
        for outcome in &outcomes {
            *spend.entry(outcome.profile.clone()).or_default() +=
                outcome_cost_parts(book, outcome).total();
        }
        Ok(spend)
    }

    /// Saves an attempt's outcome. A lower-precedence source never replaces a higher one; an equal one does.
    /// The json store keeps no outcomes.
    pub fn save_attempt_outcome(
        &self,
        attempt: &str,
        worker: Option<&str>,
        outcome: &AttemptOutcome,
        ts_ms: u64,
    ) -> Result<(), String> {
        let Store::Sqlite(conn) = self else {
            return Ok(());
        };
        let guard = conn.lock().map_err(|_| "sqlite lock poisoned")?;
        guard
            .execute(
                "INSERT INTO attempt_outcomes (attempt, worker, code, source, ts_ms)
                 VALUES (?1, ?2, ?3, ?4, ?5)
                 ON CONFLICT(attempt) DO UPDATE SET
                    worker = COALESCE(excluded.worker, attempt_outcomes.worker),
                    code = excluded.code,
                    source = excluded.source,
                    ts_ms = excluded.ts_ms
                 WHERE (CASE excluded.source WHEN 'client' THEN 2 WHEN 'review' THEN 1 ELSE 0 END)
                    >= (CASE attempt_outcomes.source WHEN 'client' THEN 2 WHEN 'review' THEN 1 ELSE 0 END)",
                rusqlite::params![
                    attempt,
                    worker,
                    outcome.code.as_str(),
                    outcome.source.as_str(),
                    db_i64(ts_ms)
                ],
            )
            .map_err(|e| e.to_string())?;
        Ok(())
    }

    /// Records one metadata-only usage report and updates its task/model outcome totals.
    pub fn save_usage_report(
        &self,
        report: &TaskUsageReport,
        ts_ms: u64,
    ) -> Result<(u32, u32), String> {
        let Store::Sqlite(conn) = self else {
            return Err("task outcomes require sqlite persistence".to_owned());
        };
        let mut guard = conn.lock().map_err(|_| "sqlite lock poisoned")?;
        let transaction = guard.transaction().map_err(|e| e.to_string())?;
        let previous = previous_usage_report(&transaction, report)?;
        upsert_usage_report(&transaction, report, ts_ms)?;
        correct_usage_outcome_score(&transaction, previous.as_ref(), report)?;
        if previous.as_ref().is_none_or(|old| old.differs_from(report)) {
            increment_usage_outcome_score(&transaction, report, ts_ms)?;
        }
        let totals = usage_outcome_totals(&transaction, report)?;
        transaction.commit().map_err(|e| e.to_string())?;
        Ok(totals)
    }

    /// Native usage reports that have no routed request with the same trace id.
    pub fn native_usage_outcomes(
        &self,
        since_ms: Option<u64>,
    ) -> Result<Vec<RequestOutcome>, String> {
        let Store::Sqlite(conn) = self else {
            return Ok(Vec::new());
        };
        let guard = conn.lock().map_err(|_| "sqlite lock poisoned")?;
        let mut stmt = guard
            .prepare(
                "SELECT source, harness, provider, model, tokens_in, tokens_out, cost_usd,
                        duration_ms, passed, trace_id, data_policy, task_id, updated_ms
                 FROM task_usage_reports report
                 WHERE source = 'native'
                   AND (?1 IS NULL OR updated_ms >= ?1)
                   AND NOT EXISTS (
                     SELECT 1 FROM requests
                     WHERE substr(requests.traceparent, 4, 32) = report.trace_id
                   )
                 ORDER BY updated_ms, id",
            )
            .map_err(|e| e.to_string())?;
        let rows = stmt
            .query_map([since_ms.map(db_i64)], |row| {
                let passed = row.get::<_, bool>(8)?;
                let model = row.get::<_, String>(3)?;
                let profile = model.split('/').next().unwrap_or("native").to_owned();
                Ok(RequestOutcome {
                    profile,
                    model_key: model,
                    status: if passed { 200 } else { 500 },
                    ts_ms: db_u64(row.get(12)?),
                    latency_ms: db_u64(row.get(7)?),
                    ttft_ms: None,
                    tokens_in: db_u64(row.get(4)?),
                    tokens_out: db_u64(row.get(5)?),
                    cache_read_tokens: 0,
                    cache_write_tokens: 0,
                    uncached_input_tokens: None,
                    error: (!passed).then(|| "native task failed".to_owned()),
                    client: row.get(1)?,
                    session_id: row.get(9)?,
                    worker: row.get(9)?,
                    routed_by: Some("native".to_owned()),
                    attempt: row.get(9)?,
                    role: None,
                    data_policy: row.get(10)?,
                    served_provider: row.get(2)?,
                    traceparent: row.get(9)?,
                    task_id: Some(row.get(11)?),
                    source: None,
                })
            })
            .map_err(|e| e.to_string())?;
        Ok(rows.filter_map(Result::ok).collect())
    }

    /// Reported native costs keyed by trace id for usage reports included in insights.
    pub fn native_usage_costs(
        &self,
        since_ms: Option<u64>,
    ) -> Result<HashMap<String, Option<f64>>, String> {
        let Store::Sqlite(conn) = self else {
            return Ok(HashMap::new());
        };
        let guard = conn.lock().map_err(|_| "sqlite lock poisoned")?;
        let mut stmt = guard
            .prepare(
                "SELECT trace_id, cost_usd
                 FROM task_usage_reports report
                 WHERE source = 'native'
                   AND (?1 IS NULL OR updated_ms >= ?1)
                   AND NOT EXISTS (
                     SELECT 1 FROM requests
                     WHERE substr(requests.traceparent, 4, 32) = report.trace_id
                   )",
            )
            .map_err(|e| e.to_string())?;
        let rows = stmt
            .query_map([since_ms.map(db_i64)], |row| {
                Ok((row.get::<_, String>(0)?, row.get::<_, Option<f64>>(1)?))
            })
            .map_err(|e| e.to_string())?;
        Ok(rows.filter_map(Result::ok).collect())
    }

    /// Token provenance (`provider`, `estimate`, `absent`; `None` = legacy unknown) keyed by trace id,
    /// for the same reports `native_usage_outcomes` returns.
    pub fn native_usage_sources(
        &self,
        since_ms: Option<u64>,
    ) -> Result<HashMap<String, Option<String>>, String> {
        let Store::Sqlite(conn) = self else {
            return Ok(HashMap::new());
        };
        let guard = conn.lock().map_err(|_| "sqlite lock poisoned")?;
        let mut stmt = guard
            .prepare(
                "SELECT trace_id, usage_source
                 FROM task_usage_reports report
                 WHERE source = 'native'
                   AND (?1 IS NULL OR updated_ms >= ?1)
                   AND NOT EXISTS (
                     SELECT 1 FROM requests
                     WHERE substr(requests.traceparent, 4, 32) = report.trace_id
                   )",
            )
            .map_err(|e| e.to_string())?;
        let rows = stmt
            .query_map([since_ms.map(db_i64)], |row| {
                Ok((row.get::<_, String>(0)?, row.get::<_, Option<String>>(1)?))
            })
            .map_err(|e| e.to_string())?;
        Ok(rows.filter_map(Result::ok).collect())
    }

    /// Verified hub and native task outcomes in chronological order.
    pub fn usage_verdicts(&self, since_ms: Option<u64>) -> Result<Vec<SolverVerdict>, String> {
        let mut verdicts = self.solver_verdicts(since_ms)?;
        let Store::Sqlite(conn) = self else {
            return Ok(verdicts);
        };
        let guard = conn.lock().map_err(|_| "sqlite lock poisoned")?;
        let mut stmt = guard
            .prepare(
                "SELECT model, trace_id, passed, updated_ms
                 FROM task_usage_reports
                 WHERE source = 'native' AND (?1 IS NULL OR updated_ms >= ?1)
                 ORDER BY updated_ms, id",
            )
            .map_err(|e| e.to_string())?;
        let rows = stmt
            .query_map([since_ms.map(db_i64)], |row| {
                Ok(SolverVerdict {
                    model: row.get(0)?,
                    worker: row.get(1)?,
                    passed: row.get(2)?,
                    ts_ms: db_u64(row.get(3)?),
                })
            })
            .map_err(|e| e.to_string())?;
        verdicts.extend(rows.filter_map(Result::ok));
        verdicts.sort_by_key(|verdict| verdict.ts_ms);
        Ok(verdicts)
    }

    /// Bounded task/model scores for the latest 10,000 updated pairs in the last 30 days.
    pub fn task_model_scores(&self, since_ms: u64) -> Result<HashMap<String, i8>, String> {
        let Store::Sqlite(conn) = self else {
            return Ok(HashMap::new());
        };
        let guard = conn.lock().map_err(|_| "sqlite lock poisoned")?;
        let mut stmt = guard
            .prepare(
                "SELECT task_id, model, passed, failed FROM task_model_outcomes
                 WHERE updated_ms >= ?1 ORDER BY updated_ms DESC LIMIT 10000",
            )
            .map_err(|e| e.to_string())?;
        let rows = stmt
            .query_map([db_i64(since_ms)], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, i64>(2)?,
                    row.get::<_, i64>(3)?,
                ))
            })
            .map_err(|e| e.to_string())?;
        let mut scores = HashMap::new();
        for row in rows.flatten() {
            let (task_id, model, passed, failed) = row;
            let balance = i8::try_from(passed.saturating_sub(failed).clamp(-2, 2)).unwrap_or(0);
            scores.insert(format!("{task_id}\0{model}"), balance);
        }
        Ok(scores)
    }

    /// Stored outcomes for `attempts`, keyed by attempt. Unknown attempts are absent.
    pub fn load_attempt_outcomes(
        &self,
        attempts: &[String],
    ) -> Result<HashMap<String, AttemptOutcome>, String> {
        let Store::Sqlite(conn) = self else {
            return Ok(HashMap::new());
        };
        if attempts.is_empty() {
            return Ok(HashMap::new());
        }
        let guard = conn.lock().map_err(|_| "sqlite lock poisoned")?;
        let mut stmt = guard
            .prepare_cached("SELECT code, source FROM attempt_outcomes WHERE attempt = ?1")
            .map_err(|e| e.to_string())?;
        let mut found = HashMap::new();
        for attempt in attempts {
            let row = stmt
                .query_row([attempt], |r| {
                    Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
                })
                .optional()
                .map_err(|e| e.to_string())?;
            if let Some((code, source)) = row
                && let (Some(code), Some(source)) =
                    (OutcomeCode::parse(&code), OutcomeSource::parse(&source))
            {
                found.insert(attempt.clone(), AttemptOutcome { code, source });
            }
        }
        Ok(found)
    }

    /// Verified attempt outcomes since `since_ms`, oldest first, each credited to the last solver
    /// model that completed its attempt. Attempts with no completed solver are skipped. The json
    /// store keeps no attempts, so it returns none.
    pub fn solver_verdicts(&self, since_ms: Option<u64>) -> Result<Vec<SolverVerdict>, String> {
        let Store::Sqlite(conn) = self else {
            return Ok(Vec::new());
        };
        let since_ms = db_i64(since_ms.unwrap_or(0));
        let guard = conn.lock().map_err(|_| "sqlite lock poisoned")?;
        let mut solvers: HashMap<String, String> = HashMap::new();
        {
            let mut stmt = guard
                .prepare(
                    "SELECT json_extract(event, '$.attempt'), json_extract(event, '$.model')
                     FROM selection_events
                     WHERE ts_ms >= ?1
                       AND json_extract(event, '$.stage') = 'solver'
                       AND json_extract(event, '$.state') = 'completed'
                       AND json_extract(event, '$.attempt') IS NOT NULL
                       AND json_extract(event, '$.model') IS NOT NULL
                     ORDER BY seq",
                )
                .map_err(|e| e.to_string())?;
            let rows = stmt
                .query_map([since_ms], |r| {
                    Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
                })
                .map_err(|e| e.to_string())?;
            solvers.extend(rows.filter_map(Result::ok));
        }
        let mut stmt = guard
            .prepare(
                "SELECT attempt, worker, code, ts_ms FROM attempt_outcomes
                 WHERE ts_ms >= ?1 ORDER BY ts_ms, attempt",
            )
            .map_err(|e| e.to_string())?;
        let rows = stmt
            .query_map([since_ms], |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, Option<String>>(1)?,
                    r.get::<_, String>(2)?,
                    r.get::<_, i64>(3)?,
                ))
            })
            .map_err(|e| e.to_string())?;
        Ok(rows
            .filter_map(Result::ok)
            .filter_map(|(attempt, worker, code, ts_ms)| {
                let model = solvers.get(&attempt)?.clone();
                Some(SolverVerdict {
                    model,
                    worker,
                    passed: OutcomeCode::parse(&code)?.is_pass(),
                    ts_ms: db_u64(ts_ms),
                })
            })
            .collect())
    }

    /// Request outcomes matching `filter`, oldest first.
    pub fn filtered_outcomes(&self, filter: &StatsFilter) -> Result<Vec<RequestOutcome>, String> {
        match self {
            Store::Sqlite(conn) => {
                let guard = conn.lock().map_err(|_| "sqlite lock poisoned")?;
                let mut sql = String::from(
                    "SELECT model, profile, status, latency_ms, tokens_in, tokens_out,
                            ttft_ms, cache_read_tokens, cache_write_tokens, ts_ms, error, client, session_id, worker,
                            routed_by, attempt, role, uncached_input_tokens, cache_uncached_input_tokens,
                            traceparent, task_id, data_policy, served_provider, source
                     FROM requests WHERE 1=1",
                );
                let mut params: Vec<rusqlite::types::Value> = Vec::new();
                if let Some(since) = filter.since_ms {
                    sql.push_str(" AND ts_ms >= ?");
                    params.push(rusqlite::types::Value::Integer(db_i64(since)));
                }
                if let Some(profile) = &filter.profile {
                    sql.push_str(" AND profile = ?");
                    params.push(rusqlite::types::Value::Text(profile.clone()));
                }
                if let Some(model) = &filter.model {
                    sql.push_str(" AND model = ?");
                    params.push(rusqlite::types::Value::Text(model.clone()));
                }
                if let Some(prefix) = &filter.routed_by_prefix {
                    sql.push_str(" AND routed_by LIKE ?");
                    params.push(rusqlite::types::Value::Text(format!("{prefix}%")));
                }
                sql.push_str(" ORDER BY id");
                let mut stmt = guard.prepare(&sql).map_err(|e| e.to_string())?;
                let rows = stmt
                    .query_map(rusqlite::params_from_iter(params), map_request_outcome)
                    .map_err(|e| e.to_string())?
                    .filter_map(Result::ok)
                    .collect();
                Ok(rows)
            }
            Store::Json(store) => {
                let guard = store.lock().map_err(|_| "json store lock poisoned")?;
                let rows = guard
                    .state
                    .recent
                    .iter()
                    .filter(|row| {
                        filter.since_ms.is_none_or(|since| row.ts_ms >= since)
                            && filter
                                .profile
                                .as_ref()
                                .is_none_or(|profile| row.profile == *profile)
                            && filter
                                .model
                                .as_ref()
                                .is_none_or(|model| row.model == *model)
                            && filter.routed_by_prefix.is_none()
                    })
                    .map(request_outcome_from_usage_row)
                    .collect();
                Ok(rows)
            }
        }
    }

    pub fn list_api_keys(&self) -> Result<Vec<ApiKeyRecord>, String> {
        match self {
            Store::Sqlite(conn) => {
                let guard = conn.lock().map_err(|_| "sqlite lock poisoned")?;
                let mut stmt = guard
                    .prepare("SELECT name, key_hash, masked, enabled, created_ms FROM api_keys ORDER BY created_ms")
                    .map_err(|e| e.to_string())?;
                let keys = stmt
                    .query_map([], |r| {
                        Ok(ApiKeyRecord {
                            name: r.get(0)?,
                            key_hash: r.get(1)?,
                            masked: r.get(2)?,
                            enabled: r.get::<_, i64>(3)? != 0,
                            created_ms: db_u64(r.get::<_, i64>(4)?),
                        })
                    })
                    .map_err(|e| e.to_string())?
                    .filter_map(Result::ok)
                    .collect();
                Ok(keys)
            }
            Store::Json(store) => {
                let guard = store.lock().map_err(|_| "json store lock poisoned")?;
                Ok(guard.state.api_keys.clone())
            }
        }
    }

    pub fn insert_api_key(&self, record: &ApiKeyRecord) -> Result<(), String> {
        match self {
            Store::Sqlite(conn) => {
                let guard = conn.lock().map_err(|_| "sqlite lock poisoned")?;
                guard
                    .execute(
                        "INSERT INTO api_keys (name, key_hash, masked, enabled, created_ms) VALUES (?1, ?2, ?3, ?4, ?5)",
                        rusqlite::params![
                            record.name,
                            record.key_hash,
                            record.masked,
                            i64::from(record.enabled),
                            db_i64(record.created_ms)
                        ],
                    )
                    .map_err(|e| format!("insert api key failed (duplicate name?): {e}"))?;
                Ok(())
            }
            Store::Json(store) => {
                let mut guard = store.lock().map_err(|_| "json store lock poisoned")?;
                if guard.state.api_keys.iter().any(|k| k.name == record.name) {
                    return Err(format!("api key name already exists: {}", record.name));
                }
                guard.state.api_keys.push(record.clone());
                guard.flush()
            }
        }
    }

    pub fn delete_api_key(&self, name: &str) -> Result<(), String> {
        match self {
            Store::Sqlite(conn) => {
                let guard = conn.lock().map_err(|_| "sqlite lock poisoned")?;
                guard
                    .execute("DELETE FROM api_keys WHERE name = ?1", [name])
                    .map_err(|e| e.to_string())?;
                Ok(())
            }
            Store::Json(store) => {
                let mut guard = store.lock().map_err(|_| "json store lock poisoned")?;
                guard.state.api_keys.retain(|k| k.name != name);
                guard.flush()
            }
        }
    }

    pub fn list_aliases(&self) -> Result<Vec<AliasRecord>, String> {
        match self {
            Store::Sqlite(conn) => {
                let guard = conn.lock().map_err(|_| "sqlite lock poisoned")?;
                let mut stmt = guard
                    .prepare(
                        "SELECT name, target, created_ms, updated_ms FROM aliases ORDER BY name",
                    )
                    .map_err(|e| e.to_string())?;
                let aliases = stmt
                    .query_map([], |r| {
                        Ok(AliasRecord {
                            name: r.get(0)?,
                            target: r.get(1)?,
                            created_ms: db_u64(r.get::<_, i64>(2)?),
                            updated_ms: db_u64(r.get::<_, i64>(3)?),
                        })
                    })
                    .map_err(|e| e.to_string())?
                    .filter_map(Result::ok)
                    .collect();
                Ok(aliases)
            }
            Store::Json(store) => {
                let guard = store.lock().map_err(|_| "json store lock poisoned")?;
                let mut aliases = guard.state.aliases.clone();
                aliases.sort_by(|left, right| left.name.cmp(&right.name));
                Ok(aliases)
            }
        }
    }

    pub fn insert_alias(&self, record: &AliasRecord) -> Result<(), String> {
        match self {
            Store::Sqlite(conn) => {
                let guard = conn.lock().map_err(|_| "sqlite lock poisoned")?;
                guard
                    .execute(
                        "INSERT INTO aliases (name, target, created_ms, updated_ms) VALUES (?1, ?2, ?3, ?4)",
                        rusqlite::params![
                            record.name,
                            record.target,
                            db_i64(record.created_ms),
                            db_i64(record.updated_ms)
                        ],
                    )
                    .map_err(|e| format!("insert alias failed (duplicate name?): {e}"))?;
                Ok(())
            }
            Store::Json(store) => {
                let mut guard = store.lock().map_err(|_| "json store lock poisoned")?;
                if guard.state.aliases.iter().any(|a| a.name == record.name) {
                    return Err(format!("alias name already exists: {}", record.name));
                }
                guard.state.aliases.push(record.clone());
                guard.flush()
            }
        }
    }

    /// Sets `name`'s target and update time. Returns whether a row changed.
    pub fn update_alias(&self, name: &str, target: &str, updated_ms: u64) -> Result<bool, String> {
        match self {
            Store::Sqlite(conn) => {
                let guard = conn.lock().map_err(|_| "sqlite lock poisoned")?;
                let changed = guard
                    .execute(
                        "UPDATE aliases SET target = ?2, updated_ms = ?3 WHERE name = ?1",
                        rusqlite::params![name, target, db_i64(updated_ms)],
                    )
                    .map_err(|e| e.to_string())?;
                Ok(changed > 0)
            }
            Store::Json(store) => {
                let mut guard = store.lock().map_err(|_| "json store lock poisoned")?;
                let Some(record) = guard.state.aliases.iter_mut().find(|a| a.name == name) else {
                    return Ok(false);
                };
                target.clone_into(&mut record.target);
                record.updated_ms = updated_ms;
                guard.flush()?;
                Ok(true)
            }
        }
    }

    /// Removes `name`. Returns whether a row was deleted.
    pub fn delete_alias(&self, name: &str) -> Result<bool, String> {
        match self {
            Store::Sqlite(conn) => {
                let guard = conn.lock().map_err(|_| "sqlite lock poisoned")?;
                let deleted = guard
                    .execute("DELETE FROM aliases WHERE name = ?1", [name])
                    .map_err(|e| e.to_string())?;
                Ok(deleted > 0)
            }
            Store::Json(store) => {
                let mut guard = store.lock().map_err(|_| "json store lock poisoned")?;
                let before = guard.state.aliases.len();
                guard.state.aliases.retain(|a| a.name != name);
                let deleted = guard.state.aliases.len() != before;
                if deleted {
                    guard.flush()?;
                }
                Ok(deleted)
            }
        }
    }
    /// Profile name -> the raw upstream `/models` entries last saved for it.
    pub fn load_model_catalogs(&self) -> Result<HashMap<String, Vec<Value>>, String> {
        match self {
            Store::Sqlite(conn) => {
                let guard = conn.lock().map_err(|_| "sqlite lock poisoned")?;
                let mut stmt = guard
                    .prepare("SELECT profile, entries FROM model_catalogs")
                    .map_err(|e| e.to_string())?;
                let rows: Vec<(String, String)> = stmt
                    .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
                    .map_err(|e| e.to_string())?
                    .filter_map(Result::ok)
                    .collect();
                Ok(rows
                    .into_iter()
                    .filter_map(|(profile, entries)| {
                        let entries = serde_json::from_str(&entries)
                            .inspect_err(|e| {
                                tracing::warn!(profile, "stored model catalog is unreadable: {e}");
                            })
                            .ok()?;
                        Some((profile, entries))
                    })
                    .collect())
            }
            Store::Json(store) => {
                let guard = store.lock().map_err(|_| "json store lock poisoned")?;
                Ok(guard.state.model_catalogs.clone())
            }
        }
    }

    /// Replaces the saved catalog of `profile`.
    pub fn save_model_catalog(&self, profile: &str, entries: &[Value]) -> Result<(), String> {
        match self {
            Store::Sqlite(conn) => {
                let json = serde_json::to_string(entries).map_err(|e| e.to_string())?;
                let guard = conn.lock().map_err(|_| "sqlite lock poisoned")?;
                guard
                    .execute(
                        "INSERT INTO model_catalogs (profile, entries, updated_ms) VALUES (?1, ?2, ?3)
                         ON CONFLICT(profile) DO UPDATE SET
                             entries = excluded.entries, updated_ms = excluded.updated_ms",
                        rusqlite::params![profile, json, db_i64(now_ms())],
                    )
                    .map_err(|e| e.to_string())?;
                Ok(())
            }
            Store::Json(store) => {
                let mut guard = store.lock().map_err(|_| "json store lock poisoned")?;
                guard
                    .state
                    .model_catalogs
                    .insert(profile.to_string(), entries.to_vec());
                guard.flush()
            }
        }
    }

    /// Saves `seeds` for `profile`. A model whose limit was learned keeps it.
    pub fn seed_model_limits(
        &self,
        profile: &str,
        seeds: &[(&str, u64)],
        now_ms: u64,
    ) -> Result<(), String> {
        match self {
            Store::Sqlite(conn) => {
                let guard = conn.lock().map_err(|_| "sqlite lock poisoned")?;
                for (model, limit) in seeds {
                    guard
                        .execute(
                            "INSERT INTO model_limits (profile, model, prompt_limit, source, learned_at)
                             VALUES (?1, ?2, ?3, ?4, ?5)
                             ON CONFLICT(profile, model) DO UPDATE SET
                                 prompt_limit = excluded.prompt_limit, learned_at = excluded.learned_at
                             WHERE model_limits.source = excluded.source
                                 AND model_limits.prompt_limit <> excluded.prompt_limit",
                            rusqlite::params![
                                profile,
                                model,
                                db_i64(*limit),
                                LimitSource::Seeded.as_str(),
                                db_i64(now_ms)
                            ],
                        )
                        .map_err(|e| e.to_string())?;
                }
                Ok(())
            }
            Store::Json(store) => {
                let mut guard = store.lock().map_err(|_| "json store lock poisoned")?;
                let limits = guard
                    .state
                    .model_limits
                    .entry(profile.to_string())
                    .or_default();
                let mut changed = false;
                for (model, limit) in seeds {
                    let stale = limits.get(*model).is_none_or(|current| {
                        current.source == LimitSource::Seeded && current.limit != *limit
                    });
                    if stale {
                        let entry = ModelLimit {
                            limit: *limit,
                            source: LimitSource::Seeded,
                            learned_at: now_ms,
                        };
                        limits.insert((*model).to_string(), entry);
                        changed = true;
                    }
                }
                if changed { guard.flush() } else { Ok(()) }
            }
        }
    }

    /// Profile name -> upstream model id -> the prompt limit saved for it.
    pub fn load_model_limits(
        &self,
    ) -> Result<HashMap<String, HashMap<String, ModelLimit>>, String> {
        match self {
            Store::Sqlite(conn) => {
                let guard = conn.lock().map_err(|_| "sqlite lock poisoned")?;
                let mut stmt = guard
                    .prepare(
                        "SELECT profile, model, prompt_limit, source, learned_at FROM model_limits",
                    )
                    .map_err(|e| e.to_string())?;
                let rows: Vec<(String, String, i64, String, i64)> = stmt
                    .query_map([], |r| {
                        Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?))
                    })
                    .map_err(|e| e.to_string())?
                    .filter_map(Result::ok)
                    .collect();
                let mut limits: HashMap<String, HashMap<String, ModelLimit>> = HashMap::new();
                for (profile, model, limit, source, learned_at) in rows {
                    let Some(source) = LimitSource::parse(&source) else {
                        tracing::warn!(
                            profile,
                            model,
                            "stored prompt limit has an unknown source: {source}"
                        );
                        continue;
                    };
                    let entry = ModelLimit {
                        limit: db_u64(limit),
                        source,
                        learned_at: db_u64(learned_at),
                    };
                    limits.entry(profile).or_default().insert(model, entry);
                }
                Ok(limits)
            }
            Store::Json(store) => {
                let guard = store.lock().map_err(|_| "json store lock poisoned")?;
                Ok(guard.state.model_limits.clone())
            }
        }
    }

    /// Replaces the saved prompt limit of `model` on `profile`.
    pub fn save_model_limit(
        &self,
        profile: &str,
        model: &str,
        limit: &ModelLimit,
    ) -> Result<(), String> {
        match self {
            Store::Sqlite(conn) => {
                let guard = conn.lock().map_err(|_| "sqlite lock poisoned")?;
                guard
                    .execute(
                        "INSERT INTO model_limits (profile, model, prompt_limit, source, learned_at)
                         VALUES (?1, ?2, ?3, ?4, ?5)
                         ON CONFLICT(profile, model) DO UPDATE SET
                             prompt_limit = excluded.prompt_limit, source = excluded.source,
                             learned_at = excluded.learned_at",
                        rusqlite::params![
                            profile,
                            model,
                            db_i64(limit.limit),
                            limit.source.as_str(),
                            db_i64(limit.learned_at)
                        ],
                    )
                    .map_err(|e| e.to_string())?;
                Ok(())
            }
            Store::Json(store) => {
                let mut guard = store.lock().map_err(|_| "json store lock poisoned")?;
                guard
                    .state
                    .model_limits
                    .entry(profile.to_string())
                    .or_default()
                    .insert(model.to_string(), *limit);
                guard.flush()
            }
        }
    }

    /// Profile name -> the stored body fields its upstream rejects.
    pub fn load_unsupported_body_fields(&self) -> Result<HashMap<String, Vec<String>>, String> {
        match self {
            Store::Sqlite(conn) => {
                let guard = conn.lock().map_err(|_| "sqlite lock poisoned")?;
                let mut stmt = guard
                    .prepare(
                        "SELECT profile, field FROM unsupported_body_fields ORDER BY learned_at",
                    )
                    .map_err(|e| e.to_string())?;
                let rows: Vec<(String, String)> = stmt
                    .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
                    .map_err(|e| e.to_string())?
                    .filter_map(Result::ok)
                    .collect();
                let mut fields: HashMap<String, Vec<String>> = HashMap::new();
                for (profile, field) in rows {
                    fields.entry(profile).or_default().push(field);
                }
                Ok(fields)
            }
            Store::Json(store) => {
                let guard = store.lock().map_err(|_| "json store lock poisoned")?;
                Ok(guard.state.unsupported_body_fields.clone())
            }
        }
    }

    /// Adds `field` to the rejected body fields of `profile`. Saving a known field is a no-op.
    pub fn save_unsupported_body_field(
        &self,
        profile: &str,
        field: &str,
        now_ms: u64,
    ) -> Result<(), String> {
        match self {
            Store::Sqlite(conn) => {
                let guard = conn.lock().map_err(|_| "sqlite lock poisoned")?;
                guard
                    .execute(
                        "INSERT INTO unsupported_body_fields (profile, field, learned_at)
                         VALUES (?1, ?2, ?3)
                         ON CONFLICT(profile, field) DO NOTHING",
                        rusqlite::params![profile, field, db_i64(now_ms)],
                    )
                    .map_err(|e| e.to_string())?;
                Ok(())
            }
            Store::Json(store) => {
                let mut guard = store.lock().map_err(|_| "json store lock poisoned")?;
                let fields = guard
                    .state
                    .unsupported_body_fields
                    .entry(profile.to_string())
                    .or_default();
                if fields.iter().any(|known| known == field) {
                    return Ok(());
                }
                fields.push(field.to_string());
                guard.flush()
            }
        }
    }

    /// Every `(profile, model)` that refused image input, as learned and saved.
    pub fn load_vision_refusals(&self) -> Result<Vec<(String, String)>, String> {
        match self {
            Store::Sqlite(conn) => {
                let guard = conn.lock().map_err(|_| "sqlite lock poisoned")?;
                let mut stmt = guard
                    .prepare("SELECT profile, model FROM vision_refusals ORDER BY learned_at")
                    .map_err(|e| e.to_string())?;
                let rows = stmt
                    .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
                    .map_err(|e| e.to_string())?
                    .filter_map(Result::ok)
                    .collect();
                Ok(rows)
            }
            Store::Json(store) => {
                let guard = store.lock().map_err(|_| "json store lock poisoned")?;
                Ok(guard
                    .state
                    .vision_refusals
                    .iter()
                    .flat_map(|(profile, models)| {
                        models.iter().map(|m| (profile.clone(), m.clone()))
                    })
                    .collect())
            }
        }
    }

    /// Saves that `model` on `profile` refused image input. Saving a known pair is a no-op.
    pub fn save_vision_refusal(
        &self,
        profile: &str,
        model: &str,
        now_ms: u64,
    ) -> Result<(), String> {
        match self {
            Store::Sqlite(conn) => {
                let guard = conn.lock().map_err(|_| "sqlite lock poisoned")?;
                guard
                    .execute(
                        "INSERT INTO vision_refusals (profile, model, source, learned_at)
                         VALUES (?1, ?2, 'learned', ?3)
                         ON CONFLICT(profile, model) DO NOTHING",
                        rusqlite::params![profile, model, db_i64(now_ms)],
                    )
                    .map_err(|e| e.to_string())?;
                Ok(())
            }
            Store::Json(store) => {
                let mut guard = store.lock().map_err(|_| "json store lock poisoned")?;
                let models = guard
                    .state
                    .vision_refusals
                    .entry(profile.to_string())
                    .or_default();
                if models.iter().any(|known| known == model) {
                    return Ok(());
                }
                models.push(model.to_string());
                guard.flush()
            }
        }
    }

    /// The saved media fallback texts of `keys`, by key. Keys with no text are left out.
    pub fn load_media_texts(&self, keys: &[String]) -> Result<HashMap<String, String>, String> {
        match self {
            Store::Sqlite(conn) => {
                let guard = conn.lock().map_err(|_| "sqlite lock poisoned")?;
                let mut stmt = guard
                    .prepare_cached("SELECT text FROM media_texts WHERE key = ?1")
                    .map_err(|e| e.to_string())?;
                let mut found = HashMap::new();
                for key in keys {
                    let text: Option<String> = stmt
                        .query_row([key], |r| r.get(0))
                        .optional()
                        .map_err(|e| e.to_string())?;
                    if let Some(text) = text {
                        found.insert(key.clone(), text);
                    }
                }
                Ok(found)
            }
            Store::Json(store) => {
                let guard = store.lock().map_err(|_| "json store lock poisoned")?;
                Ok(keys
                    .iter()
                    .filter_map(|key| {
                        guard
                            .state
                            .media_texts
                            .get(key)
                            .map(|text| (key.clone(), text.clone()))
                    })
                    .collect())
            }
        }
    }

    /// Saves the text made from one media item under its `key`. A saved key keeps its first text.
    pub fn save_media_text(
        &self,
        key: &str,
        kind: &str,
        model: &str,
        text: &str,
        now_ms: u64,
    ) -> Result<(), String> {
        match self {
            Store::Sqlite(conn) => {
                let guard = conn.lock().map_err(|_| "sqlite lock poisoned")?;
                guard
                    .execute(
                        "INSERT INTO media_texts (key, kind, model, text, created_ms)
                         VALUES (?1, ?2, ?3, ?4, ?5)
                         ON CONFLICT(key) DO NOTHING",
                        rusqlite::params![key, kind, model, text, db_i64(now_ms)],
                    )
                    .map_err(|e| e.to_string())?;
                Ok(())
            }
            Store::Json(store) => {
                let mut guard = store.lock().map_err(|_| "json store lock poisoned")?;
                if guard.state.media_texts.contains_key(key) {
                    return Ok(());
                }
                guard
                    .state
                    .media_texts
                    .insert(key.to_owned(), text.to_owned());
                guard.flush()
            }
        }
    }

    /// The salt of the selection scope keys. Stores `fresh` when none is saved yet, and returns the saved salt.
    pub fn install_salt(&self, fresh: &str) -> Result<String, String> {
        match self {
            Store::Sqlite(conn) => {
                let guard = conn.lock().map_err(|_| "sqlite lock poisoned")?;
                guard
                    .execute(
                        "INSERT INTO install_settings (name, value) VALUES (?1, ?2)
                         ON CONFLICT(name) DO NOTHING",
                        rusqlite::params![INSTALL_SALT_NAME, fresh],
                    )
                    .map_err(|e| e.to_string())?;
                guard
                    .query_row(
                        "SELECT value FROM install_settings WHERE name = ?1",
                        rusqlite::params![INSTALL_SALT_NAME],
                        |r| r.get(0),
                    )
                    .map_err(|e| e.to_string())
            }
            Store::Json(store) => {
                let mut guard = store.lock().map_err(|_| "json store lock poisoned")?;
                if let Some(saved) = &guard.state.install_salt {
                    return Ok(saved.clone());
                }
                guard.state.install_salt = Some(fresh.to_string());
                guard.flush()?;
                Ok(fresh.to_string())
            }
        }
    }

    /// The install setting `name`, or `None` when none is saved.
    pub fn install_setting(&self, name: &str) -> Result<Option<String>, String> {
        match self {
            Store::Sqlite(conn) => {
                let guard = conn.lock().map_err(|_| "sqlite lock poisoned")?;
                guard
                    .query_row(
                        "SELECT value FROM install_settings WHERE name = ?1",
                        [name],
                        |r| r.get(0),
                    )
                    .optional()
                    .map_err(|e| e.to_string())
            }
            Store::Json(store) => {
                let guard = store.lock().map_err(|_| "json store lock poisoned")?;
                if name == INSTALL_SALT_NAME {
                    return Ok(guard.state.install_salt.clone());
                }
                Ok(guard.state.install_settings.get(name).cloned())
            }
        }
    }

    /// Saves `value` as the install setting `name`, replacing the saved one.
    pub fn set_install_setting(&self, name: &str, value: &str) -> Result<(), String> {
        match self {
            Store::Sqlite(conn) => {
                let guard = conn.lock().map_err(|_| "sqlite lock poisoned")?;
                guard
                    .execute(
                        "INSERT INTO install_settings (name, value) VALUES (?1, ?2)
                         ON CONFLICT(name) DO UPDATE SET value = excluded.value",
                        [name, value],
                    )
                    .map_err(|e| e.to_string())?;
                Ok(())
            }
            Store::Json(store) => {
                let mut guard = store.lock().map_err(|_| "json store lock poisoned")?;
                if name == INSTALL_SALT_NAME {
                    guard.state.install_salt = Some(value.to_owned());
                } else {
                    guard
                        .state
                        .install_settings
                        .insert(name.to_owned(), value.to_owned());
                }
                guard.flush()
            }
        }
    }

    /// Saves `events`, then drops events older than the retention age. A `max_events` of zero or more also keeps only the newest that many.
    pub fn save_selection_events(
        &self,
        events: &[SelectionEvent],
        now_ms: u64,
        max_events: i64,
    ) -> Result<(), String> {
        let cutoff = now_ms.saturating_sub(SELECTION_RETENTION_MS);
        match self {
            Store::Sqlite(conn) => {
                let mut guard = conn.lock().map_err(|_| "sqlite lock poisoned")?;
                let tx = guard.transaction().map_err(|e| e.to_string())?;
                {
                    let mut insert = tx
                        .prepare(
                            "INSERT OR REPLACE INTO selection_events (seq, ts_ms, event)
                             VALUES (?1, ?2, ?3)",
                        )
                        .map_err(|e| e.to_string())?;
                    for event in events {
                        let json = serde_json::to_string(event).map_err(|e| e.to_string())?;
                        insert
                            .execute(rusqlite::params![
                                db_i64(event.seq),
                                db_i64(event.ts_ms),
                                json
                            ])
                            .map_err(|e| e.to_string())?;
                    }
                }
                tx.execute(
                    "DELETE FROM selection_events WHERE ts_ms < ?1",
                    rusqlite::params![db_i64(cutoff)],
                )
                .map_err(|e| e.to_string())?;
                if let Ok(keep) = usize::try_from(max_events) {
                    tx.execute(
                        "DELETE FROM selection_events WHERE seq <= COALESCE(
                             (SELECT seq FROM selection_events ORDER BY seq DESC LIMIT 1 OFFSET ?1), 0)",
                        rusqlite::params![i64::try_from(keep).unwrap_or(i64::MAX)],
                    )
                    .map_err(|e| e.to_string())?;
                }
                tx.commit().map_err(|e| e.to_string())
            }
            Store::Json(store) => {
                let mut guard = store.lock().map_err(|_| "json store lock poisoned")?;
                let stored = &mut guard.state.selection_events;
                stored.extend_from_slice(events);
                stored.retain(|event| event.ts_ms >= cutoff);
                let excess =
                    usize::try_from(max_events).map_or(0, |keep| stored.len().saturating_sub(keep));
                if excess > 0 {
                    stored.drain(..excess);
                }
                guard.flush()
            }
        }
    }

    /// Saves the prompt text of one dispatch attempt. Texts older than the retention age are dropped.
    /// Only the sqlite store keeps texts; the json store returns an error.
    pub fn save_selection_prompt(
        &self,
        attempt: &str,
        now_ms: u64,
        prompt: &str,
    ) -> Result<(), String> {
        self.save_selection_text(
            "INSERT INTO selection_texts (attempt, ts_ms, prompt) VALUES (?1, ?2, ?3)
             ON CONFLICT(attempt) DO UPDATE SET prompt = excluded.prompt, ts_ms = excluded.ts_ms",
            attempt,
            now_ms,
            prompt,
        )
    }

    /// Saves the answer text of one dispatch attempt. Texts older than the retention age are dropped.
    /// Only the sqlite store keeps texts; the json store returns an error.
    pub fn save_selection_answer(
        &self,
        attempt: &str,
        now_ms: u64,
        answer: &str,
    ) -> Result<(), String> {
        self.save_selection_text(
            "INSERT INTO selection_texts (attempt, ts_ms, answer) VALUES (?1, ?2, ?3)
             ON CONFLICT(attempt) DO UPDATE SET answer = excluded.answer, ts_ms = excluded.ts_ms",
            attempt,
            now_ms,
            answer,
        )
    }

    fn save_selection_text(
        &self,
        upsert: &str,
        attempt: &str,
        now_ms: u64,
        text: &str,
    ) -> Result<(), String> {
        let Store::Sqlite(conn) = self else {
            return Err("selection texts need the sqlite store".to_owned());
        };
        let cutoff = now_ms.saturating_sub(SELECTION_RETENTION_MS);
        let mut guard = conn.lock().map_err(|_| "sqlite lock poisoned")?;
        let tx = guard.transaction().map_err(|e| e.to_string())?;
        tx.execute(upsert, rusqlite::params![attempt, db_i64(now_ms), text])
            .map_err(|e| e.to_string())?;
        tx.execute(
            "DELETE FROM selection_texts WHERE ts_ms < ?1",
            rusqlite::params![db_i64(cutoff)],
        )
        .map_err(|e| e.to_string())?;
        tx.commit().map_err(|e| e.to_string())
    }

    /// The stored `(prompt, answer)` of one dispatch attempt, or `None` when none was kept.
    pub fn load_selection_text(&self, attempt: &str) -> Result<Option<(String, String)>, String> {
        let Store::Sqlite(conn) = self else {
            return Err("selection texts need the sqlite store".to_owned());
        };
        let guard = conn.lock().map_err(|_| "sqlite lock poisoned")?;
        let mut stmt = guard
            .prepare("SELECT prompt, answer FROM selection_texts WHERE attempt = ?1")
            .map_err(|e| e.to_string())?;
        let mut rows = stmt
            .query_map(rusqlite::params![attempt], |r| {
                Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
            })
            .map_err(|e| e.to_string())?;
        rows.next().transpose().map_err(|e| e.to_string())
    }

    /// Up to `limit` selection events saved at or after `since_ts_ms` with a seq above `after_seq`, oldest first.
    pub fn load_selection_events_since(
        &self,
        since_ts_ms: u64,
        after_seq: u64,
        limit: usize,
    ) -> Result<Vec<SelectionEvent>, String> {
        match self {
            Store::Sqlite(conn) => {
                let guard = conn.lock().map_err(|_| "sqlite lock poisoned")?;
                let mut stmt = guard
                    .prepare(
                        "SELECT event FROM selection_events
                         WHERE ts_ms >= ?1 AND seq > ?2 ORDER BY seq LIMIT ?3",
                    )
                    .map_err(|e| e.to_string())?;
                let rows: Vec<String> = stmt
                    .query_map(
                        rusqlite::params![
                            db_i64(since_ts_ms),
                            db_i64(after_seq),
                            i64::try_from(limit).unwrap_or(i64::MAX)
                        ],
                        |r| r.get::<_, String>(0),
                    )
                    .map_err(|e| e.to_string())?
                    .filter_map(Result::ok)
                    .collect();
                Ok(rows
                    .iter()
                    .filter_map(|json| {
                        serde_json::from_str::<SelectionEvent>(json)
                            .inspect_err(|e| {
                                tracing::warn!("stored selection event is unreadable: {e}");
                            })
                            .ok()
                    })
                    .collect())
            }
            Store::Json(store) => {
                let guard = store.lock().map_err(|_| "json store lock poisoned")?;
                Ok(guard
                    .state
                    .selection_events
                    .iter()
                    .filter(|event| event.ts_ms >= since_ts_ms && event.seq > after_seq)
                    .take(limit)
                    .cloned()
                    .collect())
            }
        }
    }

    /// The newest `limit` selection events, oldest first.
    pub fn load_selection_events(&self, limit: usize) -> Result<Vec<SelectionEvent>, String> {
        match self {
            Store::Sqlite(conn) => {
                let guard = conn.lock().map_err(|_| "sqlite lock poisoned")?;
                let mut stmt = guard
                    .prepare(
                        "SELECT event FROM (
                             SELECT seq, event FROM selection_events ORDER BY seq DESC LIMIT ?1
                         ) ORDER BY seq",
                    )
                    .map_err(|e| e.to_string())?;
                let rows: Vec<String> = stmt
                    .query_map(
                        rusqlite::params![i64::try_from(limit).unwrap_or(i64::MAX)],
                        |r| r.get::<_, String>(0),
                    )
                    .map_err(|e| e.to_string())?
                    .filter_map(Result::ok)
                    .collect();
                Ok(rows
                    .iter()
                    .filter_map(|json| {
                        serde_json::from_str::<SelectionEvent>(json)
                            .inspect_err(|e| {
                                tracing::warn!("stored selection event is unreadable: {e}");
                            })
                            .ok()
                    })
                    .collect())
            }
            Store::Json(store) => {
                let guard = store.lock().map_err(|_| "json store lock poisoned")?;
                let stored = &guard.state.selection_events;
                let skip = stored.len().saturating_sub(limit);
                Ok(stored[skip..].to_vec())
            }
        }
    }

    /// Every saved notification, oldest first. Rows with an unknown kind, severity or status, or
    /// unreadable actions or diff, are skipped.
    pub fn load_notifications(&self) -> Result<Vec<Notification>, String> {
        match self {
            Store::Sqlite(conn) => {
                let guard = conn.lock().map_err(|_| "sqlite lock poisoned")?;
                let mut stmt = guard
                    .prepare(
                        "SELECT id, kind, source, severity, title, body, profile, model, rule,
                                diff, actions, status, created_ms, updated_ms, result, muted
                         FROM notifications ORDER BY created_ms, id",
                    )
                    .map_err(|e| e.to_string())?;
                let rows: Vec<StoredNotification> = stmt
                    .query_map([], |r| {
                        Ok(StoredNotification {
                            id: r.get(0)?,
                            kind: r.get(1)?,
                            source: r.get(2)?,
                            severity: r.get(3)?,
                            title: r.get(4)?,
                            body: r.get(5)?,
                            profile: r.get(6)?,
                            model: r.get(7)?,
                            rule: r.get(8)?,
                            diff: r.get(9)?,
                            actions: r.get(10)?,
                            status: r.get(11)?,
                            created_ms: db_u64(r.get(12)?),
                            updated_ms: db_u64(r.get(13)?),
                            result: r.get(14)?,
                            muted: r.get(15)?,
                        })
                    })
                    .map_err(|e| e.to_string())?
                    .filter_map(Result::ok)
                    .collect();
                Ok(rows
                    .into_iter()
                    .filter_map(StoredNotification::into_notification)
                    .collect())
            }
            Store::Json(store) => {
                let guard = store.lock().map_err(|_| "json store lock poisoned")?;
                Ok(guard.state.notifications.clone())
            }
        }
    }

    /// Inserts `notification`, or replaces the saved one with the same id.
    pub fn save_notification(&self, notification: &Notification) -> Result<(), String> {
        match self {
            Store::Sqlite(conn) => {
                let diff = notification
                    .diff
                    .as_ref()
                    .map(serde_json::to_string)
                    .transpose()
                    .map_err(|e| e.to_string())?;
                let actions =
                    serde_json::to_string(&notification.actions).map_err(|e| e.to_string())?;
                let guard = conn.lock().map_err(|_| "sqlite lock poisoned")?;
                guard
                    .execute(
                        "INSERT INTO notifications (
                            id, kind, source, severity, title, body, profile, model, rule,
                            diff, actions, status, created_ms, updated_ms, result, muted
                         ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16)
                         ON CONFLICT(id) DO UPDATE SET
                            kind = excluded.kind,
                            source = excluded.source,
                            severity = excluded.severity,
                            title = excluded.title,
                            body = excluded.body,
                            profile = excluded.profile,
                            model = excluded.model,
                            rule = excluded.rule,
                            diff = excluded.diff,
                            actions = excluded.actions,
                            status = excluded.status,
                            created_ms = excluded.created_ms,
                            updated_ms = excluded.updated_ms,
                            result = excluded.result,
                            muted = excluded.muted",
                        rusqlite::params![
                            notification.id,
                            notification.kind.as_str(),
                            notification.source,
                            notification.severity.as_str(),
                            notification.title,
                            notification.body,
                            notification.profile,
                            notification.model,
                            notification.rule,
                            diff,
                            actions,
                            notification.status.as_str(),
                            db_i64(notification.created_ms),
                            db_i64(notification.updated_ms),
                            notification.result,
                            notification.muted
                        ],
                    )
                    .map_err(|e| e.to_string())?;
                Ok(())
            }
            Store::Json(store) => {
                let mut guard = store.lock().map_err(|_| "json store lock poisoned")?;
                let saved = &mut guard.state.notifications;
                match saved.iter_mut().find(|n| n.id == notification.id) {
                    Some(existing) => existing.clone_from(notification),
                    None => saved.push(notification.clone()),
                }
                guard.flush()
            }
        }
    }

    /// Deletes the notifications whose id is in `ids` and returns how many it deleted.
    pub fn delete_notifications(&self, ids: &[String]) -> Result<usize, String> {
        if ids.is_empty() {
            return Ok(0);
        }
        match self {
            Store::Sqlite(conn) => {
                let mut guard = conn.lock().map_err(|_| "sqlite lock poisoned")?;
                let tx = guard.transaction().map_err(|e| e.to_string())?;
                let mut deleted = 0;
                {
                    let mut delete = tx
                        .prepare("DELETE FROM notifications WHERE id = ?1")
                        .map_err(|e| e.to_string())?;
                    for id in ids {
                        deleted += delete.execute([id]).map_err(|e| e.to_string())?;
                    }
                }
                tx.commit().map_err(|e| e.to_string())?;
                Ok(deleted)
            }
            Store::Json(store) => {
                let mut guard = store.lock().map_err(|_| "json store lock poisoned")?;
                let before = guard.state.notifications.len();
                guard.state.notifications.retain(|n| !ids.contains(&n.id));
                let deleted = before - guard.state.notifications.len();
                if deleted == 0 {
                    return Ok(0);
                }
                guard.flush().map(|()| deleted)
            }
        }
    }

    /// Every saved mute rule, oldest first. Rows with an unknown scope or origin, or an unreadable
    /// matcher, are skipped.
    pub fn load_notification_mutes(&self) -> Result<Vec<NotificationMute>, String> {
        match self {
            Store::Sqlite(conn) => {
                let guard = conn.lock().map_err(|_| "sqlite lock poisoned")?;
                let mut stmt = guard
                    .prepare(
                        "SELECT id, matcher, until_ms, scope, note, origin, created_ms
                         FROM notification_mutes ORDER BY created_ms, id",
                    )
                    .map_err(|e| e.to_string())?;
                let rows: Vec<StoredMute> = stmt
                    .query_map([], |r| {
                        Ok(StoredMute {
                            id: r.get(0)?,
                            matcher: r.get(1)?,
                            until_ms: r.get::<_, Option<i64>>(2)?.map(db_u64),
                            scope: r.get(3)?,
                            note: r.get(4)?,
                            origin: r.get(5)?,
                            created_ms: db_u64(r.get(6)?),
                        })
                    })
                    .map_err(|e| e.to_string())?
                    .filter_map(Result::ok)
                    .collect();
                Ok(rows.into_iter().filter_map(StoredMute::into_mute).collect())
            }
            Store::Json(store) => {
                let guard = store.lock().map_err(|_| "json store lock poisoned")?;
                Ok(guard.state.notification_mutes.clone())
            }
        }
    }

    /// Inserts `mute`, or replaces the saved rule with the same id.
    pub fn save_notification_mute(&self, mute: &NotificationMute) -> Result<(), String> {
        match self {
            Store::Sqlite(conn) => {
                let matcher = serde_json::to_string(&mute.matcher).map_err(|e| e.to_string())?;
                let guard = conn.lock().map_err(|_| "sqlite lock poisoned")?;
                guard
                    .execute(
                        "INSERT INTO notification_mutes (
                            id, matcher, until_ms, scope, note, origin, created_ms
                         ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)
                         ON CONFLICT(id) DO UPDATE SET
                            matcher = excluded.matcher,
                            until_ms = excluded.until_ms,
                            scope = excluded.scope,
                            note = excluded.note,
                            origin = excluded.origin,
                            created_ms = excluded.created_ms",
                        rusqlite::params![
                            mute.id,
                            matcher,
                            mute.until_ms.map(db_i64),
                            mute.scope.as_str(),
                            mute.note,
                            mute.origin.as_str(),
                            db_i64(mute.created_ms)
                        ],
                    )
                    .map_err(|e| e.to_string())?;
                Ok(())
            }
            Store::Json(store) => {
                let mut guard = store.lock().map_err(|_| "json store lock poisoned")?;
                let saved = &mut guard.state.notification_mutes;
                match saved.iter_mut().find(|m| m.id == mute.id) {
                    Some(existing) => existing.clone_from(mute),
                    None => saved.push(mute.clone()),
                }
                guard.flush()
            }
        }
    }

    /// Deletes the mute rule `id`. Returns false when no rule had that id.
    pub fn delete_notification_mute(&self, id: &str) -> Result<bool, String> {
        match self {
            Store::Sqlite(conn) => {
                let guard = conn.lock().map_err(|_| "sqlite lock poisoned")?;
                let deleted = guard
                    .execute("DELETE FROM notification_mutes WHERE id = ?1", [id])
                    .map_err(|e| e.to_string())?;
                Ok(deleted > 0)
            }
            Store::Json(store) => {
                let mut guard = store.lock().map_err(|_| "json store lock poisoned")?;
                let before = guard.state.notification_mutes.len();
                guard.state.notification_mutes.retain(|m| m.id != id);
                if guard.state.notification_mutes.len() == before {
                    return Ok(false);
                }
                guard.flush().map(|()| true)
            }
        }
    }

    /// Qualified model -> the share of its prompt bytes that are tool definitions, over the
    /// successful requests of `profile` since `since_ms` that have a prompt shape. Prompt bytes are
    /// estimated from `tokens_in`, and never fall below the system and tool bytes. The json store
    /// keeps no shapes, so it returns none.
    pub fn prompt_tool_share(
        &self,
        profile: &str,
        since_ms: u64,
    ) -> Result<HashMap<String, f64>, String> {
        let Store::Sqlite(conn) = self else {
            return Ok(HashMap::new());
        };
        let guard = conn.lock().map_err(|_| "sqlite lock poisoned")?;
        let mut stmt = guard
            .prepare(&format!(
                "SELECT r.model, SUM(s.tool_bytes),
                        SUM(MAX(r.tokens_in * {PROMPT_BYTES_PER_TOKEN}, s.system_chars + s.tool_bytes))
                 FROM request_shapes s JOIN requests r ON r.id = s.request_id
                 WHERE r.profile = ?1 AND r.ts_ms >= ?2 AND r.status < {ERROR_STATUS_MIN} AND {}
                 GROUP BY r.model",
                Self::not_keep_warm_sql()
            ))
            .map_err(|e| e.to_string())?;
        let rows: Vec<(String, i64, i64)> = stmt
            .query_map(rusqlite::params![profile, db_i64(since_ms)], |r| {
                Ok((r.get(0)?, r.get(1)?, r.get(2)?))
            })
            .map_err(|e| e.to_string())?
            .filter_map(Result::ok)
            .collect();
        Ok(rows
            .into_iter()
            .filter(|(_, _, prompt)| *prompt > 0)
            .map(|(model, tools, prompt)| {
                #[allow(
                    clippy::cast_precision_loss,
                    reason = "summed prompt bytes stay far below 2^52"
                )]
                let share = tools as f64 / prompt as f64;
                (model, share)
            })
            .collect())
    }
}

/// A `notifications` row before its kind, severity, status, actions and diff are parsed.
struct StoredNotification {
    id: String,
    kind: String,
    source: String,
    severity: String,
    title: String,
    body: String,
    profile: Option<String>,
    model: Option<String>,
    rule: Option<String>,
    diff: Option<String>,
    actions: String,
    status: String,
    created_ms: u64,
    updated_ms: u64,
    result: Option<String>,
    muted: bool,
}

impl StoredNotification {
    /// The parsed notification, or `None` with a warning when a field is unreadable.
    fn into_notification(self) -> Option<Notification> {
        let (Some(kind), Some(severity), Some(status)) = (
            NotificationKind::parse(&self.kind),
            NotificationSeverity::parse(&self.severity),
            NotificationStatus::parse(&self.status),
        ) else {
            tracing::warn!(
                id = self.id,
                "stored notification has an unknown kind, severity or status"
            );
            return None;
        };
        let parsed = serde_json::from_str(&self.actions).and_then(|actions| {
            let diff = self.diff.as_deref().map(serde_json::from_str).transpose()?;
            Ok((actions, diff))
        });
        let (actions, diff) = match parsed {
            Ok(parsed) => parsed,
            Err(e) => {
                tracing::warn!(id = self.id, "stored notification is unreadable: {e}");
                return None;
            }
        };
        Some(Notification {
            id: self.id,
            kind,
            source: self.source,
            severity,
            title: self.title,
            body: self.body,
            profile: self.profile,
            model: self.model,
            rule: self.rule,
            diff,
            actions,
            status,
            created_ms: self.created_ms,
            updated_ms: self.updated_ms,
            result: self.result,
            muted: self.muted,
        })
    }
}

/// A `notification_mutes` row before its matcher, scope and origin are parsed.
struct StoredMute {
    id: String,
    matcher: String,
    until_ms: Option<u64>,
    scope: String,
    note: Option<String>,
    origin: String,
    created_ms: u64,
}

impl StoredMute {
    /// The parsed rule, or `None` with a warning when a field is unreadable.
    fn into_mute(self) -> Option<NotificationMute> {
        let (Some(scope), Some(origin)) = (
            MuteScope::parse(&self.scope),
            MuteOrigin::parse(&self.origin),
        ) else {
            tracing::warn!(
                id = self.id,
                "stored mute rule has an unknown scope or origin"
            );
            return None;
        };
        let matcher = match serde_json::from_str(&self.matcher) {
            Ok(matcher) => matcher,
            Err(e) => {
                tracing::warn!(id = self.id, "stored mute rule matcher is unreadable: {e}");
                return None;
            }
        };
        Some(NotificationMute {
            id: self.id,
            matcher,
            until_ms: self.until_ms,
            scope,
            note: self.note,
            origin,
            created_ms: self.created_ms,
        })
    }
}

impl JsonStore {
    fn flush(&self) -> Result<(), String> {
        let bytes = serde_json::to_vec_pretty(&self.state).map_err(|e| e.to_string())?;
        let tmp = self.path.with_extension("tmp");
        std::fs::write(&tmp, bytes).map_err(|e| e.to_string())?;
        std::fs::rename(&tmp, &self.path).map_err(|e| e.to_string())
    }
}

/// Requests with no worker, the same client and the same stream key join one fallback session
/// while each follows the previous within this gap.
const FALLBACK_SESSION_GAP_MS: u64 = 30 * 60 * 1000;

pub fn hash_key(key: &str) -> String {
    crate::utils::hex::to_hex(&Sha256::digest(key.as_bytes()))
}

pub fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX))
}

/// True when the row is a keep-warm ping, which counts toward cost but not request totals.
fn is_keep_warm_row(row: &UsageRow) -> bool {
    is_keep_warm(row.client.as_deref())
}

/// `SQLite` stores only `i64`; values here are counters/timestamps, so clamping
/// at the type bounds is the correct lossy edge behavior.
fn db_i64(v: u64) -> i64 {
    i64::try_from(v).unwrap_or(i64::MAX)
}

fn db_u64(v: i64) -> u64 {
    u64::try_from(v).unwrap_or(0)
}

fn previous_usage_report(
    transaction: &rusqlite::Transaction<'_>,
    report: &TaskUsageReport,
) -> Result<Option<PreviousUsageReport>, String> {
    let query = if report.trace_id.is_some() {
        "SELECT task_id, model, passed FROM task_usage_reports WHERE trace_id = ?1"
    } else {
        "SELECT task_id, model, passed FROM task_usage_reports
         WHERE trace_id IS NULL AND task_id = ?1 AND model = ?2 AND source = ?3
         ORDER BY updated_ms DESC, id DESC LIMIT 1"
    };
    let trace_id = report.trace_id.as_deref().unwrap_or_default();
    let params: Vec<&dyn rusqlite::ToSql> = if report.trace_id.is_some() {
        vec![&trace_id]
    } else {
        vec![&report.task_id, &report.model, &report.source]
    };
    transaction
        .query_row(query, params.as_slice(), |row| {
            Ok(PreviousUsageReport {
                task_id: row.get(0)?,
                model: row.get(1)?,
                passed: row.get(2)?,
            })
        })
        .optional()
        .map_err(|error| error.to_string())
}

fn upsert_usage_report(
    transaction: &rusqlite::Transaction<'_>,
    report: &TaskUsageReport,
    ts_ms: u64,
) -> Result<(), String> {
    if report.trace_id.is_some() {
        transaction
            .execute(
                "INSERT INTO task_usage_reports (
                    trace_id, source, harness, provider, model, tokens_in, tokens_out,
                    cost_usd, duration_ms, passed, outcome, data_policy, task_id, updated_ms, usage_source
                 ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15)
                 ON CONFLICT(trace_id) WHERE trace_id IS NOT NULL DO UPDATE SET
                    source = excluded.source,
                    harness = excluded.harness,
                    provider = excluded.provider,
                    model = excluded.model,
                    tokens_in = excluded.tokens_in,
                    tokens_out = excluded.tokens_out,
                    cost_usd = excluded.cost_usd,
                    duration_ms = excluded.duration_ms,
                    passed = excluded.passed,
                    outcome = excluded.outcome,
                    data_policy = excluded.data_policy,
                    task_id = excluded.task_id,
                    updated_ms = excluded.updated_ms,
                    usage_source = excluded.usage_source",
                rusqlite::params![
                    report.trace_id,
                    report.source,
                    report.harness,
                    report.provider,
                    report.model,
                    db_i64(report.tokens_in),
                    db_i64(report.tokens_out),
                    report.cost_usd,
                    db_i64(report.duration_ms),
                    i64::from(report.passed),
                    report.outcome,
                    report.data_policy,
                    report.task_id,
                    db_i64(ts_ms),
                    report.usage_source,
                ],
            )
            .map_err(|error| error.to_string())?;
        return Ok(());
    }

    let updated = update_trace_less_usage_report(transaction, report, ts_ms)?;
    if updated == 0 {
        transaction
            .execute(
                "INSERT INTO task_usage_reports (
                    trace_id, source, harness, provider, model, tokens_in, tokens_out,
                    cost_usd, duration_ms, passed, outcome, data_policy, task_id, updated_ms, usage_source
                 ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15)",
                rusqlite::params![
                    report.trace_id,
                    report.source,
                    report.harness,
                    report.provider,
                    report.model,
                    db_i64(report.tokens_in),
                    db_i64(report.tokens_out),
                    report.cost_usd,
                    db_i64(report.duration_ms),
                    i64::from(report.passed),
                    report.outcome,
                    report.data_policy,
                    report.task_id,
                    db_i64(ts_ms),
                    report.usage_source,
                ],
            )
            .map_err(|error| error.to_string())?;
    }
    Ok(())
}

fn update_trace_less_usage_report(
    transaction: &rusqlite::Transaction<'_>,
    report: &TaskUsageReport,
    ts_ms: u64,
) -> Result<usize, String> {
    transaction
        .execute(
            "UPDATE task_usage_reports SET
                harness = ?2,
                provider = ?3,
                tokens_in = ?4,
                tokens_out = ?5,
                cost_usd = ?6,
                duration_ms = ?7,
                passed = ?8,
                outcome = ?9,
                data_policy = ?10,
                updated_ms = ?11,
                usage_source = ?14
             WHERE id = (
                SELECT id FROM task_usage_reports
                WHERE trace_id IS NULL AND task_id = ?1 AND model = ?12 AND source = ?13
                ORDER BY updated_ms DESC, id DESC LIMIT 1
             )",
            rusqlite::params![
                report.task_id,
                report.harness,
                report.provider,
                db_i64(report.tokens_in),
                db_i64(report.tokens_out),
                report.cost_usd,
                db_i64(report.duration_ms),
                i64::from(report.passed),
                report.outcome,
                report.data_policy,
                db_i64(ts_ms),
                report.model,
                report.source,
                report.usage_source,
            ],
        )
        .map_err(|error| error.to_string())
}

fn correct_usage_outcome_score(
    transaction: &rusqlite::Transaction<'_>,
    previous: Option<&PreviousUsageReport>,
    report: &TaskUsageReport,
) -> Result<(), String> {
    let Some(previous) = previous.filter(|old| old.differs_from(report)) else {
        return Ok(());
    };
    transaction
        .execute(
            "UPDATE task_model_outcomes SET
                passed = MAX(0, passed - ?3),
                failed = MAX(0, failed - ?4)
             WHERE task_id = ?1 AND model = ?2",
            rusqlite::params![
                previous.task_id,
                previous.model,
                i64::from(previous.passed),
                i64::from(!previous.passed),
            ],
        )
        .map_err(|error| error.to_string())?;
    Ok(())
}

fn increment_usage_outcome_score(
    transaction: &rusqlite::Transaction<'_>,
    report: &TaskUsageReport,
    ts_ms: u64,
) -> Result<(), String> {
    transaction
        .execute(
            "INSERT INTO task_model_outcomes (task_id, model, passed, failed, updated_ms)
             VALUES (?1, ?2, ?3, ?4, ?5)
             ON CONFLICT(task_id, model) DO UPDATE SET
               passed = task_model_outcomes.passed + excluded.passed,
               failed = task_model_outcomes.failed + excluded.failed,
               updated_ms = excluded.updated_ms",
            rusqlite::params![
                report.task_id,
                report.model,
                i64::from(report.passed),
                i64::from(!report.passed),
                db_i64(ts_ms)
            ],
        )
        .map_err(|error| error.to_string())?;
    Ok(())
}

fn usage_outcome_totals(
    transaction: &rusqlite::Transaction<'_>,
    report: &TaskUsageReport,
) -> Result<(u32, u32), String> {
    transaction
        .query_row(
            "SELECT passed, failed FROM task_model_outcomes WHERE task_id = ?1 AND model = ?2",
            rusqlite::params![report.task_id, report.model],
            |row| {
                Ok((
                    u32::try_from(row.get::<_, i64>(0)?).unwrap_or(u32::MAX),
                    u32::try_from(row.get::<_, i64>(1)?).unwrap_or(u32::MAX),
                ))
            },
        )
        .map_err(|error| error.to_string())
}

/// Rebuilds `task_usage_reports` of an older database whose `cost_usd` is `NOT NULL`, so an
/// unknown cost can be stored as NULL. Every row is copied unchanged inside one transaction.
fn migrate_usage_report_cost(conn: &Connection) -> Result<(), String> {
    let not_null: bool = conn
        .query_row(
            "SELECT \"notnull\" FROM pragma_table_info('task_usage_reports') WHERE name = 'cost_usd'",
            [],
            |row| row.get(0),
        )
        .optional()
        .map_err(|e| e.to_string())?
        .unwrap_or(false);
    if !not_null {
        return Ok(());
    }
    conn.execute_batch(
        "BEGIN;
         ALTER TABLE task_usage_reports RENAME TO task_usage_reports_old;
         DROP INDEX IF EXISTS idx_task_usage_reports_trace;
         DROP INDEX IF EXISTS idx_task_usage_reports_updated;
         CREATE TABLE task_usage_reports (
            id INTEGER PRIMARY KEY AUTOINCREMENT,
            trace_id TEXT,
            source TEXT NOT NULL,
            harness TEXT,
            provider TEXT,
            model TEXT NOT NULL,
            tokens_in INTEGER NOT NULL,
            tokens_out INTEGER NOT NULL,
            cost_usd REAL,
            duration_ms INTEGER NOT NULL,
            passed INTEGER NOT NULL,
            outcome TEXT NOT NULL,
            data_policy TEXT,
            task_id TEXT NOT NULL,
            updated_ms INTEGER NOT NULL,
            CONSTRAINT ck_task_usage_reports_source CHECK (source IN ('hub', 'native')),
            CONSTRAINT ck_task_usage_reports_outcome CHECK (outcome IN ('pass', 'fail')),
            CONSTRAINT ck_task_usage_reports_cost CHECK (cost_usd IS NULL OR cost_usd >= 0)
         );
         INSERT INTO task_usage_reports
            (id, trace_id, source, harness, provider, model, tokens_in, tokens_out, cost_usd,
             duration_ms, passed, outcome, data_policy, task_id, updated_ms)
         SELECT id, trace_id, source, harness, provider, model, tokens_in, tokens_out, cost_usd,
             duration_ms, passed, outcome, data_policy, task_id, updated_ms
         FROM task_usage_reports_old;
         DROP TABLE task_usage_reports_old;
         CREATE UNIQUE INDEX idx_task_usage_reports_trace
            ON task_usage_reports(trace_id) WHERE trace_id IS NOT NULL;
         CREATE INDEX idx_task_usage_reports_updated ON task_usage_reports(updated_ms);
         COMMIT;",
    )
    .map_err(|e| format!("task_usage_reports cost migration failed: {e}"))
}

/// Adds the nullable `usage_source` column (`provider`, `estimate`, `absent`). NULL marks a
/// legacy row of unknown origin: it is never relabelled as provider data.
fn migrate_usage_report_source(conn: &Connection) -> Result<(), String> {
    if table_columns(conn, "task_usage_reports")?
        .iter()
        .any(|c| c == "usage_source")
    {
        return Ok(());
    }
    conn.execute_batch(
        "ALTER TABLE task_usage_reports ADD COLUMN usage_source TEXT
         CHECK (usage_source IS NULL OR usage_source IN ('provider', 'estimate', 'absent'));",
    )
    .map_err(|e| format!("task_usage_reports usage_source migration failed: {e}"))
}

fn table_columns(conn: &Connection, table: &str) -> Result<Vec<String>, String> {
    let mut stmt = conn
        .prepare(&format!("PRAGMA table_info({table})"))
        .map_err(|e| e.to_string())?;
    stmt.query_map([], |r| r.get::<_, String>(1))
        .map_err(|e| e.to_string())
        .map(|rows| rows.filter_map(Result::ok).collect())
}

fn migrate_requests_columns(conn: &Connection) -> Result<(), String> {
    // A solved reason stays solved only for failures at or before its solve time.
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS error_resolutions (
            reason TEXT PRIMARY KEY,
            resolved_ms INTEGER NOT NULL
        );",
    )
    .map_err(|e| e.to_string())?;
    let existing = table_columns(conn, "requests")?;
    let add = |name: &str, ddl: &str| Store::add_missing_column(conn, &existing, name, ddl);
    add("ttft_ms", "ALTER TABLE requests ADD COLUMN ttft_ms INTEGER")?;
    add(
        "cache_read_tokens",
        "ALTER TABLE requests ADD COLUMN cache_read_tokens INTEGER NOT NULL DEFAULT 0",
    )?;
    add(
        "cache_write_tokens",
        "ALTER TABLE requests ADD COLUMN cache_write_tokens INTEGER NOT NULL DEFAULT 0",
    )?;
    add("error", "ALTER TABLE requests ADD COLUMN error TEXT")?;
    add(
        "reset_ms",
        "ALTER TABLE requests ADD COLUMN reset_ms INTEGER",
    )?;
    add("client", "ALTER TABLE requests ADD COLUMN client TEXT")?;
    add(
        "session_id",
        "ALTER TABLE requests ADD COLUMN session_id TEXT",
    )?;
    add("worker", "ALTER TABLE requests ADD COLUMN worker TEXT")?;
    add(
        "routed_by",
        "ALTER TABLE requests ADD COLUMN routed_by TEXT",
    )?;
    add("attempt", "ALTER TABLE requests ADD COLUMN attempt TEXT")?;
    add(
        "traceparent",
        "ALTER TABLE requests ADD COLUMN traceparent TEXT",
    )?;
    add("task_id", "ALTER TABLE requests ADD COLUMN task_id TEXT")?;
    add(
        "role",
        "ALTER TABLE requests ADD COLUMN role TEXT CONSTRAINT ck_requests_role CHECK (role IS NULL OR role IN ('planning', 'investigation', 'implementation', 'validation', 'conversation'))",
    )?;
    add(
        "resolved_ms",
        "ALTER TABLE requests ADD COLUMN resolved_ms INTEGER",
    )?;
    add(
        "fallback_session",
        "ALTER TABLE requests ADD COLUMN fallback_session TEXT",
    )?;
    add(
        "cache_write_source",
        "ALTER TABLE requests ADD COLUMN cache_write_source TEXT CONSTRAINT ck_requests_cache_write_source CHECK (cache_write_source IS NULL OR cache_write_source IN ('reported', 'uncached_input', 'none'))",
    )?;
    add(
        "uncached_input_tokens",
        "ALTER TABLE requests ADD COLUMN uncached_input_tokens INTEGER NOT NULL DEFAULT 0",
    )?;
    add(
        "cache_uncached_input_tokens",
        "ALTER TABLE requests ADD COLUMN cache_uncached_input_tokens INTEGER",
    )?;
    add(
        "data_policy",
        "ALTER TABLE requests ADD COLUMN data_policy TEXT CONSTRAINT ck_requests_data_policy CHECK (data_policy IS NULL OR data_policy IN ('no-train', 'may-train'))",
    )?;
    add(
        "served_provider",
        "ALTER TABLE requests ADD COLUMN served_provider TEXT",
    )?;
    add("source", "ALTER TABLE requests ADD COLUMN source TEXT")?;
    add("hub_sha", "ALTER TABLE requests ADD COLUMN hub_sha TEXT")?;
    add(
        "hub_version",
        "ALTER TABLE requests ADD COLUMN hub_version TEXT",
    )?;
    conn.execute(
        "CREATE INDEX IF NOT EXISTS idx_requests_worker ON requests(worker)",
        [],
    )
    .map_err(|e| format!("sqlite migrate idx_requests_worker: {e}"))?;
    conn.execute(
        "CREATE INDEX IF NOT EXISTS idx_requests_attempt ON requests(attempt)",
        [],
    )
    .map_err(|e| format!("sqlite migrate idx_requests_attempt: {e}"))?;
    Ok(())
}

// Read intervals as (start, end]. A later quota poll can close an open interval.
fn create_billing_view(conn: &Connection) -> Result<(), String> {
    conn.execute_batch(
        "CREATE INDEX IF NOT EXISTS idx_quota_series ON quota_snapshots(profile, quota, ts_ms);
         CREATE VIEW IF NOT EXISTS request_billing AS
         WITH billed AS (
             SELECT r.id AS request_id, r.ts_ms, r.profile, r.model, r.client,
                    json_extract(s.response_evidence, '$.billing_quota') AS quota,
                    json_extract(s.response_evidence, '$.price_card') AS price_card
             FROM requests r JOIN request_shapes s ON s.request_id = r.id
         )
         SELECT b.*,
                (SELECT MAX(q.ts_ms) FROM quota_snapshots q
                 WHERE q.profile = b.profile AND q.quota = b.quota AND q.ts_ms < b.ts_ms) AS start_ms,
                (SELECT MIN(q.ts_ms) FROM quota_snapshots q
                 WHERE q.profile = b.profile AND q.quota = b.quota AND q.ts_ms >= b.ts_ms) AS end_ms
         FROM billed b WHERE b.quota IS NOT NULL;",
    )
    .map_err(|e| format!("sqlite billing view: {e}"))
}

fn migrate_request_shapes_columns(conn: &Connection) -> Result<(), String> {
    let existing = table_columns(conn, "request_shapes")?;
    let add = |name: &str, ddl: &str| Store::add_missing_column(conn, &existing, name, ddl);
    add(
        "stream_key",
        "ALTER TABLE request_shapes ADD COLUMN stream_key TEXT",
    )?;
    add(
        "tool_result_bytes",
        "ALTER TABLE request_shapes ADD COLUMN tool_result_bytes TEXT",
    )?;
    add(
        "skill_body_chars",
        "ALTER TABLE request_shapes ADD COLUMN skill_body_chars TEXT",
    )?;
    add(
        "stream_label",
        "ALTER TABLE request_shapes ADD COLUMN stream_label TEXT",
    )?;
    add(
        "response_evidence",
        "ALTER TABLE request_shapes ADD COLUMN response_evidence TEXT",
    )?;
    Ok(())
}

fn map_request_outcome(r: &rusqlite::Row<'_>) -> rusqlite::Result<RequestOutcome> {
    Ok(RequestOutcome {
        model_key: r.get(0)?,
        profile: r.get(1)?,
        status: u16::try_from(r.get::<_, i64>(2)?).unwrap_or(0),
        latency_ms: db_u64(r.get::<_, i64>(3)?),
        tokens_in: db_u64(r.get::<_, i64>(4)?),
        tokens_out: db_u64(r.get::<_, i64>(5)?),
        ttft_ms: r.get::<_, Option<i64>>(6)?.map(db_u64),
        cache_read_tokens: db_u64(r.get::<_, i64>(7).unwrap_or(0)),
        cache_write_tokens: db_u64(r.get::<_, i64>(8).unwrap_or(0)),
        uncached_input_tokens: r.get::<_, Option<i64>>(18).ok().flatten().map(db_u64),
        ts_ms: db_u64(r.get::<_, i64>(9).unwrap_or(0)),
        error: r.get::<_, Option<String>>(10).unwrap_or(None),
        client: r.get::<_, Option<String>>(11).unwrap_or(None),
        session_id: r.get::<_, Option<String>>(12).unwrap_or(None),
        worker: r.get::<_, Option<String>>(13).unwrap_or(None),
        routed_by: r.get::<_, Option<String>>(14).unwrap_or(None),
        attempt: r.get::<_, Option<String>>(15).unwrap_or(None),
        role: r.get::<_, Option<String>>(16).unwrap_or(None),
        traceparent: r.get::<_, Option<String>>(19).unwrap_or(None),
        task_id: r.get::<_, Option<String>>(20).unwrap_or(None),
        data_policy: r.get::<_, Option<String>>(21).unwrap_or(None),
        served_provider: r.get::<_, Option<String>>(22).unwrap_or(None),
        source: r.get::<_, Option<String>>(23).ok().flatten(),
    })
}

fn request_outcome_from_usage_row(row: &UsageRow) -> RequestOutcome {
    RequestOutcome {
        profile: row.profile.clone(),
        model_key: row.model.clone(),
        status: row.status,
        latency_ms: row.latency_ms,
        ttft_ms: row.ttft_ms,
        tokens_in: row.tokens_in,
        tokens_out: row.tokens_out,
        cache_read_tokens: row.cache_read_tokens,
        cache_write_tokens: row.cache_write_tokens,
        uncached_input_tokens: row.cache_uncached_input_tokens,
        ts_ms: row.ts_ms,
        error: row.error.clone(),
        session_id: row.session_id.clone(),
        client: row.client.clone(),
        worker: row.worker.clone(),
        routed_by: None,
        attempt: None,
        role: None,
        data_policy: row.data_policy.clone(),
        served_provider: row.served_provider.clone(),
        traceparent: None,
        task_id: None,
        source: row.source.clone(),
    }
}

fn parse_cache_write_source(
    value: &str,
) -> Option<crate::schemas::cache_write_source::CacheWriteSource> {
    use crate::schemas::cache_write_source::CacheWriteSource;
    match value {
        "reported" => Some(CacheWriteSource::Reported),
        "uncached_input" => Some(CacheWriteSource::UncachedInput),
        "none" => Some(CacheWriteSource::None),
        _ => None,
    }
}

fn map_usage_row(r: &rusqlite::Row<'_>) -> rusqlite::Result<UsageRow> {
    Ok(UsageRow {
        reset_ms: r
            .get::<_, Option<i64>>("reset_ms")
            .ok()
            .flatten()
            .map(db_u64),
        ts_ms: db_u64(r.get::<_, i64>(0)?),
        model: r.get(1)?,
        profile: r.get(2)?,
        status: u16::try_from(r.get::<_, i64>(3)?).unwrap_or(0),
        latency_ms: db_u64(r.get::<_, i64>(4)?),
        tokens_in: db_u64(r.get::<_, i64>(5)?),
        tokens_out: db_u64(r.get::<_, i64>(6)?),
        ttft_ms: r.get::<_, Option<i64>>(7)?.map(db_u64),
        cache_read_tokens: db_u64(r.get::<_, i64>(8).unwrap_or(0)),
        cache_write_tokens: db_u64(r.get::<_, i64>(9).unwrap_or(0)),
        cache_write_source: r
            .get::<_, Option<String>>(14)
            .unwrap_or(None)
            .as_deref()
            .and_then(parse_cache_write_source)
            .unwrap_or_default(),
        uncached_input_tokens: db_u64(r.get::<_, i64>(15).unwrap_or(0)),
        cache_uncached_input_tokens: None,
        cost_usd: 0.0,
        error: r.get::<_, Option<String>>(10).unwrap_or(None),
        client: r.get::<_, Option<String>>(11).unwrap_or(None),
        session_id: r.get::<_, Option<String>>(12).unwrap_or(None),
        worker: r.get::<_, Option<String>>(13).unwrap_or(None),
        data_policy: r.get::<_, Option<String>>(16).unwrap_or(None),
        served_provider: r.get::<_, Option<String>>(17).unwrap_or(None),
        source: r.get::<_, Option<String>>(18).ok().flatten(),
        hub_sha: r.get::<_, Option<String>>("hub_sha").ok().flatten(),
        hub_version: r.get::<_, Option<String>>("hub_version").ok().flatten(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::schemas::notification::{FlagDiff, MuteMatch};

    fn sample_outcome() -> RequestOutcome {
        RequestOutcome {
            profile: "openai".into(),
            model_key: "openai/gpt-4o".into(),
            status: 200,
            latency_ms: 42,
            ttft_ms: Some(12),
            tokens_in: 5,
            tokens_out: 7,
            cache_read_tokens: 3,
            cache_write_tokens: 1,
            uncached_input_tokens: None,
            ts_ms: 0,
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
    fn peer_requests_persist_source_without_local_tokens() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("peer.db");
        let store = Store::open("sqlite", path.to_str()).unwrap();
        let mut outcome = sample_outcome();
        outcome.source = Some("peer".into());
        store.record(&outcome).unwrap();
        let saved = store.filtered_outcomes(&StatsFilter::default()).unwrap();
        assert_eq!(saved[0].source.as_deref(), Some("peer"));
        assert_eq!(saved[0].tokens_in, 0);
        assert_eq!(saved[0].tokens_out, 0);
        assert_eq!(saved[0].cache_read_tokens, 0);
        assert_eq!(saved[0].cache_write_tokens, 0);
    }

    #[test]
    fn filtered_outcomes_fall_back_per_row_for_legacy_cache_split() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("legacy-cache-split.db");
        let store = Store::open("sqlite", path.to_str()).unwrap();
        if let Store::Sqlite(connection) = &store {
            let guard = connection.lock().unwrap();
            guard
                .execute(
                    "INSERT INTO requests (ts_ms, model, profile, status, latency_ms, tokens_in, tokens_out, cache_read_tokens, cache_write_tokens)
                     VALUES (1, 'openai/gpt', 'openai', 200, 1, 1000, 1, 930, 0)",
                    [],
                )
                .unwrap();
        }

        let outcomes = store.filtered_outcomes(&StatsFilter::default()).unwrap();

        assert_eq!(crate::services::stats::uncached_input_for(&outcomes[0]), 70);
    }

    #[test]
    fn sqlite_migrates_legacy_requests_and_reads_null_provider_metadata() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("legacy.db");
        let connection = Connection::open(&path).unwrap();
        connection
            .execute_batch(
                "CREATE TABLE requests (
                    id INTEGER PRIMARY KEY AUTOINCREMENT,
                    ts_ms INTEGER NOT NULL,
                    model TEXT NOT NULL,
                    profile TEXT NOT NULL,
                    status INTEGER NOT NULL,
                    latency_ms INTEGER NOT NULL,
                    tokens_in INTEGER NOT NULL,
                    tokens_out INTEGER NOT NULL
                );",
            )
            .unwrap();
        connection
            .execute(
                "INSERT INTO requests (ts_ms, model, profile, status, latency_ms, tokens_in, tokens_out)
                 VALUES (1, 'old/model', 'old', 200, 1, 2, 3)",
                [],
            )
            .unwrap();
        drop(connection);

        let store = Store::open("sqlite", path.to_str()).unwrap();
        let outcomes = store.filtered_outcomes(&StatsFilter::default()).unwrap();

        assert_eq!(outcomes.len(), 1);
        assert_eq!(outcomes[0].data_policy, None);
        assert_eq!(outcomes[0].served_provider, None);
    }

    #[test]
    fn recorded_outcomes_keep_provider_metadata() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("metadata.db");
        let store = Store::open("sqlite", path.to_str()).unwrap();
        let mut outcome = sample_outcome();
        outcome.data_policy = Some("no-train".into());
        outcome.served_provider = Some("zen".into());

        store.record(&outcome).unwrap();
        let outcomes = store.filtered_outcomes(&StatsFilter::default()).unwrap();

        assert_eq!(outcomes[0].data_policy.as_deref(), Some("no-train"));
        assert_eq!(outcomes[0].served_provider.as_deref(), Some("zen"));
    }

    #[test]
    fn recorded_outcomes_keep_exact_cache_input_split() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("new-split.db");
        let store = Store::open("sqlite", path.to_str()).unwrap();
        let mut outcome = sample_outcome();
        outcome.tokens_in = 12;
        outcome.cache_read_tokens = 900;
        outcome.cache_write_tokens = 30;
        store.record(&outcome).unwrap();

        let outcomes = store.filtered_outcomes(&StatsFilter::default()).unwrap();

        assert_eq!(outcomes[0].uncached_input_tokens, Some(12));
    }

    #[test]
    fn json_outcomes_fall_back_per_row_when_split_field_is_absent() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("legacy.json");
        std::fs::write(
            &path,
            r#"{"totals":{"requests":1,"errors":0,"tokens_in":1000,"tokens_out":1,"cache_read_tokens":930,"cache_write_tokens":0},"recent":[{"ts_ms":1,"model":"openai/gpt","profile":"openai","status":200,"latency_ms":1,"tokens_in":1000,"tokens_out":1,"cache_read_tokens":930,"cache_write_tokens":0}],"api_keys":[]}"#,
        )
        .unwrap();
        let store = Store::open("json", path.to_str()).unwrap();

        let outcomes = store.filtered_outcomes(&StatsFilter::default()).unwrap();

        assert_eq!(crate::services::stats::uncached_input_for(&outcomes[0]), 70);
        assert_eq!(outcomes[0].data_policy, None);
        assert_eq!(outcomes[0].served_provider, None);
    }

    #[test]
    fn json_rows_keep_cache_split_private() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("private-cache-split.json");
        let store = Store::open("json", path.to_str()).unwrap();
        store.record(&sample_outcome()).unwrap();

        let json = std::fs::read_to_string(path).unwrap();

        assert!(!json.contains("cache_uncached_input_tokens"));
    }

    #[test]
    fn usage_and_model_counts_skip_failures_the_client_did_not_see() {
        for kind in ["sqlite", "json"] {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("hidden");
            let store = Store::open(kind, Some(path.to_str().unwrap())).unwrap();
            let mut outcome = sample_outcome();
            outcome.status = 502;
            for error in [
                "HTTP 429; retried on the next fallback",
                r#"{"error":{"status":429}}"#,
                "Insufficient balance",
                "boom",
            ] {
                outcome.error = Some(error.into());
                store.record(&outcome).unwrap();
            }

            let usage = store.usage().unwrap();
            assert_eq!((usage.total_requests, usage.total_errors), (1, 1), "{kind}");
            assert_eq!(
                store.model_request_counts(0).unwrap(),
                HashMap::from([("openai/gpt-4o".into(), 1)]),
                "{kind}"
            );
            assert_eq!(store.errors(None).unwrap().0, 4, "{kind}");
        }
    }

    #[test]
    fn model_counts_include_only_requests_within_window() {
        for kind in ["sqlite", "json"] {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("counts");
            let store = Store::open(kind, Some(path.to_str().unwrap())).unwrap();
            let mut outcome = sample_outcome();
            store.record(&outcome).unwrap();
            store.record(&outcome).unwrap();
            outcome.model_key = "other/model".into();
            store.record(&outcome).unwrap();
            assert_eq!(
                store.model_request_counts(0).unwrap(),
                HashMap::from([("openai/gpt-4o".into(), 2), ("other/model".into(), 1)])
            );
            let an_hour = 3_600_000;
            assert!(
                store
                    .model_request_counts(now_ms() + an_hour)
                    .unwrap()
                    .is_empty()
            );
        }
    }

    #[test]
    fn month_spend_sums_each_profile_priced_by_the_book_since_the_cutoff() {
        use crate::configs::TokenRates;

        let book = PricingBook {
            by_profile: HashMap::from([
                (
                    "a".to_string(),
                    TokenRates {
                        input_per_1m: 1.0,
                        output_per_1m: 2.0,
                        ..TokenRates::default()
                    },
                ),
                (
                    "b".to_string(),
                    TokenRates {
                        input_per_1m: 3.0,
                        ..TokenRates::default()
                    },
                ),
            ]),
            ..PricingBook::default()
        };
        for kind in ["sqlite", "json"] {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("spend");
            let store = Store::open(kind, Some(path.to_str().unwrap())).unwrap();
            assert!(
                store.month_spend_usd(0, &book).unwrap().is_empty(),
                "{kind}"
            );
            for (profile, tokens_out) in [("a", 1_000_000), ("a", 0), ("b", 0)] {
                let mut outcome = sample_outcome();
                outcome.profile = profile.into();
                outcome.model_key = format!("{profile}/m");
                outcome.tokens_in = 1_000_000;
                outcome.tokens_out = tokens_out;
                outcome.cache_read_tokens = 0;
                outcome.cache_write_tokens = 0;
                store.record(&outcome).unwrap();
            }
            let spend = store.month_spend_usd(0, &book).unwrap();
            assert_eq!(spend.len(), 2, "{kind}");
            assert!((spend["a"] - 4.0).abs() < 1e-9, "{kind}: {spend:?}");
            assert!((spend["b"] - 3.0).abs() < 1e-9, "{kind}: {spend:?}");
            let an_hour = 3_600_000;
            assert!(
                store
                    .month_spend_usd(now_ms() + an_hour, &book)
                    .unwrap()
                    .is_empty(),
                "{kind}"
            );
        }
    }

    fn sample_notification(id: &str, created_ms: u64) -> Notification {
        Notification {
            id: id.into(),
            kind: NotificationKind::Proposal,
            source: "local_tuner".into(),
            severity: NotificationSeverity::Warning,
            title: "Quantize the KV cache".into(),
            body: "cmd has no --cache-type-k".into(),
            profile: Some("local".into()),
            model: Some("gemma".into()),
            rule: Some("kv_cache_q8".into()),
            diff: Some(FlagDiff {
                add: vec!["--cache-type-k".into(), "q8_0".into()],
                remove: Vec::new(),
                ctx: Some(65_536),
                old_ctx: None,
            }),
            actions: Notification::default_actions(NotificationKind::Proposal),
            status: NotificationStatus::Pending,
            created_ms,
            updated_ms: created_ms,
            result: None,
            muted: false,
        }
    }

    #[test]
    fn notifications_upsert_by_id_and_survive_reopen() {
        for kind in ["sqlite", "json"] {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("notifications");
            let path = path.to_str().unwrap();
            let store = Store::open(kind, Some(path)).unwrap();
            assert!(store.load_notifications().unwrap().is_empty(), "{kind}");
            let first = sample_notification("a", 1);
            let mut custom = sample_notification("b", 2);
            custom.kind = NotificationKind::Custom;
            custom.source = "api".into();
            custom.severity = NotificationSeverity::Critical;
            custom.profile = None;
            custom.model = None;
            custom.rule = None;
            custom.diff = None;
            custom.actions = Notification::default_actions(NotificationKind::Custom);
            store.save_notification(&first).unwrap();
            store.save_notification(&custom).unwrap();
            let mut applied = first.clone();
            applied.status = NotificationStatus::Applied;
            applied.updated_ms = 5;
            applied.result = Some("restarted".into());
            applied.muted = true;
            store.save_notification(&applied).unwrap();
            drop(store);

            let reopened = Store::open(kind, Some(path)).unwrap();
            assert_eq!(
                reopened.load_notifications().unwrap(),
                vec![applied, custom],
                "{kind}"
            );
        }
    }

    #[test]
    fn delete_notifications_removes_only_the_given_ids_and_survives_reopen() {
        for kind in ["sqlite", "json"] {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("deletes");
            let path = path.to_str().unwrap();
            let store = Store::open(kind, Some(path)).unwrap();
            for (id, created_ms) in [("a", 1), ("b", 2), ("c", 3)] {
                store
                    .save_notification(&sample_notification(id, created_ms))
                    .unwrap();
            }
            assert_eq!(store.delete_notifications(&[]).unwrap(), 0, "{kind}");
            let ids = ["a".to_owned(), "c".to_owned(), "missing".to_owned()];
            assert_eq!(store.delete_notifications(&ids).unwrap(), 2, "{kind}");
            assert_eq!(store.delete_notifications(&ids).unwrap(), 0, "{kind}");
            drop(store);

            let reopened = Store::open(kind, Some(path)).unwrap();
            let left: Vec<String> = reopened
                .load_notifications()
                .unwrap()
                .into_iter()
                .map(|n| n.id)
                .collect();
            assert_eq!(left, ["b"], "{kind}");
        }
    }

    #[test]
    fn json_store_without_notifications_still_loads() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("old.json");
        std::fs::write(
            &path,
            r#"{"totals":{"requests":0,"errors":0,"tokens_in":0,"tokens_out":0,"cache_read_tokens":0,"cache_write_tokens":0},"recent":[],"api_keys":[]}"#,
        )
        .unwrap();
        let store = Store::open("json", Some(path.to_str().unwrap())).unwrap();
        assert!(store.load_notifications().unwrap().is_empty());
    }

    #[test]
    fn sqlite_notifications_skip_unreadable_rows() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("bad.db");
        let store = Store::open("sqlite", Some(path.to_str().unwrap())).unwrap();
        store
            .save_notification(&sample_notification("good", 1))
            .unwrap();
        store
            .save_notification(&sample_notification("bad-diff", 2))
            .unwrap();
        for id in ["bad-actions", "bad-kind", "bad-severity", "bad-status"] {
            store
                .save_notification(&sample_notification(id, 3))
                .unwrap();
        }
        {
            let Store::Sqlite(conn) = &store else {
                unreachable!()
            };
            let conn = conn.lock().unwrap();
            conn.execute(
                "UPDATE notifications SET diff = 'not json' WHERE id = 'bad-diff'",
                [],
            )
            .unwrap();
            conn.execute_batch(
                "PRAGMA ignore_check_constraints = ON;
                 UPDATE notifications SET actions = '[\"other\"]' WHERE id = 'bad-actions';
                 UPDATE notifications SET kind = 'other' WHERE id = 'bad-kind';
                 UPDATE notifications SET severity = 'other' WHERE id = 'bad-severity';
                 UPDATE notifications SET status = 'other' WHERE id = 'bad-status';",
            )
            .unwrap();
        }
        let ids: Vec<String> = store
            .load_notifications()
            .unwrap()
            .into_iter()
            .map(|n| n.id)
            .collect();
        assert_eq!(ids, vec!["good".to_string()]);
    }

    fn sample_mute(id: &str, created_ms: u64) -> NotificationMute {
        NotificationMute {
            id: id.into(),
            matcher: MuteMatch {
                source: Some("errors".into()),
                model: Some("*/gemma-*".into()),
                ..MuteMatch::default()
            },
            until_ms: Some(10_000),
            scope: MuteScope::Sinks,
            note: Some("noisy".into()),
            origin: MuteOrigin::Ui,
            created_ms,
        }
    }

    #[test]
    fn notification_mutes_upsert_delete_and_survive_reopen() {
        for kind in ["sqlite", "json"] {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("mutes");
            let path = path.to_str().unwrap();
            let store = Store::open(kind, Some(path)).unwrap();
            assert!(
                store.load_notification_mutes().unwrap().is_empty(),
                "{kind}"
            );
            let first = sample_mute("a", 1);
            let gone = sample_mute("b", 2);
            let mut forever = sample_mute("c", 3);
            forever.until_ms = None;
            forever.scope = MuteScope::All;
            forever.note = None;
            for mute in [&first, &gone, &forever] {
                store.save_notification_mute(mute).unwrap();
            }
            let mut edited = first.clone();
            edited.matcher.title = Some("Quota*".into());
            store.save_notification_mute(&edited).unwrap();
            assert!(store.delete_notification_mute("b").unwrap(), "{kind}");
            assert!(!store.delete_notification_mute("b").unwrap(), "{kind}");
            drop(store);

            let reopened = Store::open(kind, Some(path)).unwrap();
            assert_eq!(
                reopened.load_notification_mutes().unwrap(),
                vec![edited, forever],
                "{kind}"
            );
        }
    }

    #[test]
    fn sqlite_notification_mutes_skip_unreadable_rows() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("bad-mutes.db");
        let store = Store::open("sqlite", Some(path.to_str().unwrap())).unwrap();
        for id in ["good", "bad-matcher", "bad-scope"] {
            store.save_notification_mute(&sample_mute(id, 1)).unwrap();
        }
        {
            let Store::Sqlite(conn) = &store else {
                unreachable!()
            };
            conn.lock()
                .unwrap()
                .execute_batch(
                    "PRAGMA ignore_check_constraints = ON;
                     UPDATE notification_mutes SET matcher = 'not json' WHERE id = 'bad-matcher';
                     UPDATE notification_mutes SET scope = 'other' WHERE id = 'bad-scope';",
                )
                .unwrap();
        }
        let ids: Vec<String> = store
            .load_notification_mutes()
            .unwrap()
            .into_iter()
            .map(|m| m.id)
            .collect();
        assert_eq!(ids, vec!["good".to_string()]);
    }

    fn tool_shape(system_chars: u64, tool_bytes: u64) -> PromptShape {
        PromptShape {
            system_chars,
            tool_bytes,
            ..PromptShape::default()
        }
    }

    #[test]
    fn prompt_tool_share_sums_tool_bytes_per_model() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("share.db");
        let store = Store::open("sqlite", Some(path.to_str().unwrap())).unwrap();
        let mut outcome = sample_outcome();
        outcome.profile = "local".into();
        outcome.model_key = "local/gemma".into();
        // 1000 tokens estimate 4000 prompt bytes, 2000 of them tool schemas.
        outcome.tokens_in = 1000;
        let id = store.record(&outcome).unwrap().unwrap();
        store.record_shape(id, &tool_shape(500, 2000)).unwrap();
        // A tiny token count falls back to the system and tool bytes.
        outcome.tokens_in = 1;
        let id = store.record(&outcome).unwrap().unwrap();
        store.record_shape(id, &tool_shape(0, 1000)).unwrap();
        // Failed requests, keep-warm pings, other profiles and shapeless rows are ignored.
        outcome.status = 500;
        let id = store.record(&outcome).unwrap().unwrap();
        store.record_shape(id, &tool_shape(0, 9000)).unwrap();
        outcome.status = 200;
        outcome.client = Some(KEEP_WARM_CLIENT.into());
        let id = store.record(&outcome).unwrap().unwrap();
        store.record_shape(id, &tool_shape(0, 9000)).unwrap();
        outcome.client = None;
        outcome.profile = "openai".into();
        let id = store.record(&outcome).unwrap().unwrap();
        store.record_shape(id, &tool_shape(0, 9000)).unwrap();
        outcome.profile = "local".into();
        store.record(&outcome).unwrap();

        let shares = store.prompt_tool_share("local", 0).unwrap();
        assert_eq!(shares.len(), 1);
        let share = shares["local/gemma"];
        assert!((share - 3000.0 / 5000.0).abs() < 1e-9, "{share}");
        let an_hour = 3_600_000;
        assert!(
            store
                .prompt_tool_share("local", now_ms() + an_hour)
                .unwrap()
                .is_empty()
        );
    }

    #[test]
    fn prompt_tool_share_skips_models_with_no_prompt_bytes() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("empty-share.db");
        let store = Store::open("sqlite", Some(path.to_str().unwrap())).unwrap();
        let mut outcome = sample_outcome();
        outcome.tokens_in = 0;
        let id = store.record(&outcome).unwrap().unwrap();
        store.record_shape(id, &tool_shape(0, 0)).unwrap();
        assert!(store.prompt_tool_share("openai", 0).unwrap().is_empty());
    }

    #[test]
    fn json_store_has_no_prompt_tool_share() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("share.json");
        let store = Store::open("json", Some(path.to_str().unwrap())).unwrap();
        store.record(&sample_outcome()).unwrap();
        assert!(store.prompt_tool_share("openai", 0).unwrap().is_empty());
    }

    #[test]
    fn keep_warm_pings_are_not_counted_as_user_requests() {
        for kind in ["sqlite", "json"] {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("pings");
            let store = Store::open(kind, Some(path.to_str().unwrap())).unwrap();
            store.record(&sample_outcome()).unwrap();
            let mut ping = sample_outcome();
            ping.client = Some(KEEP_WARM_CLIENT.into());
            store.record(&ping).unwrap();
            ping.status = 400;
            store.record(&ping).unwrap();

            let usage = store.usage().unwrap();
            assert_eq!(usage.total_requests, 1, "{kind}");
            assert_eq!(usage.total_errors, 0, "{kind}");
            assert_eq!(usage.recent.len(), 1, "{kind}");
            assert_eq!(store.errors(None).unwrap().0, 0, "{kind}");
            assert_eq!(
                store.model_request_counts(0).unwrap(),
                HashMap::from([("openai/gpt-4o".into(), 1)]),
                "{kind}"
            );
        }
    }

    #[test]
    fn sqlite_round_trip() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("t.db");
        let store = Store::open("sqlite", Some(path.to_str().unwrap())).unwrap();
        store.record(&sample_outcome()).unwrap();
        let usage = store.usage().unwrap();
        assert_eq!(usage.total_requests, 1);
        assert_eq!(usage.recent.len(), 1);
        assert_eq!(usage.recent[0].tokens_out, 7);
        assert_eq!(usage.recent[0].cache_read_tokens, 3);
        assert_eq!(usage.recent[0].ttft_ms, Some(12));
    }

    #[test]
    fn sqlite_database_from_before_worker_gains_the_column_and_keeps_rows() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("old.db");
        {
            let conn = rusqlite::Connection::open(&path).unwrap();
            conn.execute_batch(
                "CREATE TABLE requests (
                    id INTEGER PRIMARY KEY AUTOINCREMENT,
                    ts_ms INTEGER NOT NULL,
                    model TEXT NOT NULL,
                    profile TEXT NOT NULL,
                    status INTEGER NOT NULL,
                    latency_ms INTEGER NOT NULL,
                    tokens_in INTEGER NOT NULL,
                    tokens_out INTEGER NOT NULL,
                    ttft_ms INTEGER,
                    cache_read_tokens INTEGER NOT NULL DEFAULT 0,
                    cache_write_tokens INTEGER NOT NULL DEFAULT 0,
                    error TEXT,
                    client TEXT
                );
                INSERT INTO requests (ts_ms, model, profile, status, latency_ms, tokens_in, tokens_out)
                VALUES (1, 'openai/gpt-4o', 'openai', 200, 42, 5, 7);",
            )
            .unwrap();
        }

        let store = Store::open("sqlite", Some(path.to_str().unwrap())).unwrap();
        {
            let conn = rusqlite::Connection::open(&path).unwrap();
            let has_worker = conn
                .prepare("PRAGMA table_info(requests)")
                .unwrap()
                .query_map([], |r| r.get::<_, String>(1))
                .unwrap()
                .filter_map(Result::ok)
                .any(|name| name == "worker");
            assert!(has_worker);
        }
        let usage = store.usage().unwrap();
        assert_eq!(usage.total_requests, 1);
        assert_eq!(usage.recent[0].model, "openai/gpt-4o");
        assert_eq!(usage.recent[0].worker, None);

        let mut outcome = sample_outcome();
        outcome.worker = Some("salted-worker".into());
        store.record(&outcome).unwrap();
        let usage = store.usage().unwrap();
        assert_eq!(usage.recent[0].worker.as_deref(), Some("salted-worker"));
        assert_eq!(usage.recent[1].worker, None);
    }

    #[test]
    fn worker_key_round_trips_through_each_store() {
        for kind in ["sqlite", "json"] {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("worker");
            let store = Store::open(kind, Some(path.to_str().unwrap())).unwrap();
            let mut outcome = sample_outcome();
            outcome.worker = Some("salted-worker".into());
            store.record(&outcome).unwrap();

            assert_eq!(
                store.usage().unwrap().recent[0].worker.as_deref(),
                Some("salted-worker")
            );
            let filter = StatsFilter {
                since_ms: None,
                profile: None,
                model: None,
                routed_by_prefix: None,
                range_label: String::new(),
            };
            let read = store.filtered_outcomes(&filter).unwrap();
            assert_eq!(read[0].worker.as_deref(), Some("salted-worker"));
        }
    }

    #[test]
    fn session_id_round_trips_through_each_store() {
        for kind in ["sqlite", "json"] {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("session");
            let store = Store::open(kind, Some(path.to_str().unwrap())).unwrap();
            let mut outcome = sample_outcome();
            outcome.session_id = Some("ses_usage_1".into());
            store.record(&outcome).unwrap();

            assert_eq!(
                store.usage().unwrap().recent[0].session_id.as_deref(),
                Some("ses_usage_1")
            );
            let filter = StatsFilter {
                since_ms: None,
                profile: None,
                model: None,
                routed_by_prefix: None,
                range_label: String::new(),
            };
            let read = store.filtered_outcomes(&filter).unwrap();
            assert_eq!(read[0].session_id.as_deref(), Some("ses_usage_1"));
        }
    }

    #[test]
    fn old_database_without_worker_gains_worker_index_and_shape_table() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("old.db");
        {
            let conn = rusqlite::Connection::open(&path).unwrap();
            conn.execute_batch(
                "CREATE TABLE requests (
                    id INTEGER PRIMARY KEY AUTOINCREMENT,
                    ts_ms INTEGER NOT NULL,
                    model TEXT NOT NULL,
                    profile TEXT NOT NULL,
                    status INTEGER NOT NULL,
                    latency_ms INTEGER NOT NULL,
                    tokens_in INTEGER NOT NULL,
                    tokens_out INTEGER NOT NULL
                );",
            )
            .unwrap();
        }
        let _store = Store::open("sqlite", Some(path.to_str().unwrap())).unwrap();
        let conn = rusqlite::Connection::open(&path).unwrap();
        let count = |sql: &str| -> i64 { conn.query_row(sql, [], |r| r.get(0)).unwrap() };
        assert_eq!(
            count(
                "SELECT COUNT(*) FROM sqlite_master WHERE type = 'index' AND name = 'idx_requests_worker'"
            ),
            1
        );
        assert_eq!(
            count(
                "SELECT COUNT(*) FROM sqlite_master WHERE type = 'table' AND name = 'request_shapes'"
            ),
            1
        );
    }

    #[test]
    fn record_on_sqlite_returns_row_id() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("ids.db");
        let store = Store::open("sqlite", Some(path.to_str().unwrap())).unwrap();
        assert_eq!(store.record(&sample_outcome()).unwrap(), Some(1));
        assert_eq!(store.record(&sample_outcome()).unwrap(), Some(2));
    }

    #[test]
    fn record_on_json_store_returns_none() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("ids.json");
        let store = Store::open("json", Some(path.to_str().unwrap())).unwrap();
        assert_eq!(store.record(&sample_outcome()).unwrap(), None);
    }

    #[test]
    fn billing_view_matches_only_the_same_series_and_closes_on_the_next_poll() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("billing.db");
        let store = Store::open("sqlite", Some(path.to_str().unwrap())).unwrap();
        let id = store.record(&sample_outcome()).unwrap().unwrap();
        let old = store.record(&sample_outcome()).unwrap().unwrap();
        let shape = PromptShape::default();
        store.record_shape(old, &shape).unwrap();
        let evidence = r#"{"billing_quota":"credits","price_card":{"rate":1}}"#;
        store
            .record_shape_with_evidence(id, &shape, Some(evidence))
            .unwrap();
        let conn = rusqlite::Connection::open(&path).unwrap();
        conn.execute_batch(
            "UPDATE requests SET ts_ms=10, profile='p';
             INSERT INTO quota_snapshots(ts_ms, profile, quota, used, entitlement) VALUES
             (5,'p','credits',0,10), (9,'other','credits',1,10), (11,'p','other',2,10);",
        )
        .unwrap();
        let interval = || {
            conn.query_row(
                "SELECT COUNT(*), start_ms, end_ms, price_card FROM request_billing",
                [],
                |r| {
                    Ok((
                        r.get::<_, i64>(0)?,
                        r.get::<_, i64>(1)?,
                        r.get::<_, Option<i64>>(2)?,
                        r.get::<_, String>(3)?,
                    ))
                },
            )
            .unwrap()
        };
        assert_eq!(interval(), (1, 5, None, r#"{"rate":1}"#.into()));
        conn.execute_batch(
            "INSERT INTO quota_snapshots(ts_ms, profile, quota, used, entitlement)
             VALUES (10,'p','credits',3,10);",
        )
        .unwrap();
        assert_eq!(interval().2, Some(10));
    }

    #[test]
    fn record_shape_then_read_round_trips_counts() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("shapes.db");
        let store = Store::open("sqlite", Some(path.to_str().unwrap())).unwrap();
        let id = store.record(&sample_outcome()).unwrap().unwrap();
        let shape = PromptShape {
            system_chars: 1200,
            messages: 7,
            turn_start: true,
            tool_count: 3,
            tool_bytes: 900,
            mcp_tool_count: 1,
            mcp_tool_bytes: 300,
            deferred_listing_chars: Some(450),
            skills_listing_chars: None,
            claude_md_chars: Some(2048),
            image_count: 2,
            project: Some("sample-project".into()),
            stream_key: Some("0123456789abcdef".into()),
            stream_label: Some("subagent:explore".into()),
            tool_result_bytes: std::collections::BTreeMap::from([("Read".into(), 480_u64)]),
            skill_body_chars: std::collections::BTreeMap::from([("pdf".into(), 800_u64)]),
        };
        store.record_shape(id, &shape).unwrap();
        let conn = rusqlite::Connection::open(&path).unwrap();
        let read = conn
            .query_row(
                "SELECT system_chars, messages, turn_start, tool_count, tool_bytes,
                        mcp_tool_count, mcp_tool_bytes, deferred_listing_chars,
                        skills_listing_chars, claude_md_chars, image_count, project, stream_key,
                        tool_result_bytes, skill_body_chars, stream_label
                 FROM request_shapes WHERE request_id = ?1",
                [id],
                |r| {
                    Ok(PromptShape {
                        system_chars: db_u64(r.get(0)?),
                        messages: db_u64(r.get(1)?),
                        turn_start: r.get::<_, i64>(2)? == 1,
                        tool_count: db_u64(r.get(3)?),
                        tool_bytes: db_u64(r.get(4)?),
                        mcp_tool_count: db_u64(r.get(5)?),
                        mcp_tool_bytes: db_u64(r.get(6)?),
                        deferred_listing_chars: r.get::<_, Option<i64>>(7)?.map(db_u64),
                        skills_listing_chars: r.get::<_, Option<i64>>(8)?.map(db_u64),
                        claude_md_chars: r.get::<_, Option<i64>>(9)?.map(db_u64),
                        image_count: db_u64(r.get(10)?),
                        project: r.get(11)?,
                        stream_key: r.get(12)?,
                        tool_result_bytes: serde_json::from_str(&r.get::<_, String>(13)?).unwrap(),
                        skill_body_chars: serde_json::from_str(&r.get::<_, String>(14)?).unwrap(),
                        stream_label: r.get(15)?,
                    })
                },
            )
            .unwrap();
        assert_eq!(read, shape);
    }

    #[test]
    fn routed_by_round_trips_and_unrecorded_rows_read_none() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("routed.db");
        let store = Store::open("sqlite", Some(path.to_str().unwrap())).unwrap();
        let mut routed = sample_outcome();
        routed.routed_by = Some("smart-auto:balance".into());
        store.record(&routed).unwrap();
        store.record(&sample_outcome()).unwrap();
        let outcomes = store.filtered_outcomes(&StatsFilter::default()).unwrap();
        assert_eq!(outcomes[0].routed_by.as_deref(), Some("smart-auto:balance"));
        assert_eq!(outcomes[1].routed_by, None);
    }

    #[test]
    fn attempt_and_role_round_trip_on_sqlite() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("attempt.db");
        let store = Store::open("sqlite", Some(path.to_str().unwrap())).unwrap();
        let mut routed = sample_outcome();
        routed.attempt = Some("attempt-key".into());
        routed.role = Some("investigation".into());
        store.record(&routed).unwrap();
        store.record(&sample_outcome()).unwrap();
        let outcomes = store.filtered_outcomes(&StatsFilter::default()).unwrap();
        assert_eq!(outcomes[0].attempt.as_deref(), Some("attempt-key"));
        assert_eq!(outcomes[0].role.as_deref(), Some("investigation"));
        assert_eq!(outcomes[1].attempt, None);
        assert_eq!(outcomes[1].role, None);
    }

    #[test]
    fn trace_and_task_metadata_round_trip_on_sqlite() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("metadata.db");
        let store = Store::open("sqlite", Some(path.to_str().unwrap())).unwrap();
        let mut outcome = sample_outcome();
        outcome.traceparent =
            Some("00-4bf92f3577b34da6a3ce929d0e0e4736-00f067aa0ba902b7-01".into());
        outcome.task_id = Some("task-42".into());
        store.record(&outcome).unwrap();

        let outcomes = store.filtered_outcomes(&StatsFilter::default()).unwrap();
        assert_eq!(outcomes[0].traceparent, outcome.traceparent);
        assert_eq!(outcomes[0].task_id, outcome.task_id);
    }

    fn task_usage_report(trace_id: &str, passed: bool) -> TaskUsageReport {
        TaskUsageReport {
            source: "native".to_owned(),
            harness: Some("opencode".to_owned()),
            provider: Some("example".to_owned()),
            model: "acme/model".to_owned(),
            tokens_in: 100,
            tokens_out: 20,
            cost_usd: Some(0.01),
            duration_ms: 500,
            passed,
            outcome: if passed { "pass" } else { "fail" }.to_owned(),
            trace_id: Some(trace_id.to_owned()),
            data_policy: Some("no-train".to_owned()),
            task_id: "task-1".to_owned(),
            usage_source: None,
        }
    }

    fn usage_report_totals(store: &Store) -> (u64, u64, f64, usize) {
        let mut outcomes = store.filtered_outcomes(&StatsFilter::default()).unwrap();
        outcomes.extend(store.native_usage_outcomes(None).unwrap());
        let cost_usd = store
            .native_usage_costs(None)
            .unwrap()
            .values()
            .flatten()
            .sum();
        (
            outcomes.iter().map(|outcome| outcome.tokens_in).sum(),
            outcomes.iter().map(|outcome| outcome.tokens_out).sum(),
            cost_usd,
            outcomes.len(),
        )
    }

    #[test]
    fn native_usage_report_retry_preserves_totals_and_stores_one_row() {
        let dir = tempfile::tempdir().unwrap();
        let store =
            Store::open("sqlite", Some(dir.path().join("once.db").to_str().unwrap())).unwrap();
        let report = TaskUsageReport {
            cost_usd: Some(0.25),
            ..task_usage_report("aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa", true)
        };

        assert_eq!(store.save_usage_report(&report, 10).unwrap(), (1, 0));
        let once = usage_report_totals(&store);
        assert_eq!(store.save_usage_report(&report, 11).unwrap(), (1, 0));
        assert_eq!(usage_report_totals(&store), once);
        assert_eq!(once, (100, 20, 0.25, 1));
        assert_eq!(store.native_usage_outcomes(None).unwrap().len(), 1);
    }

    #[test]
    fn native_usage_report_for_hub_trace_adds_only_outcome() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(
            "sqlite",
            Some(dir.path().join("merged.db").to_str().unwrap()),
        )
        .unwrap();
        let trace_id = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
        let mut hub_request = sample_outcome();
        hub_request.traceparent = Some(format!("00-{trace_id}-00f067aa0ba902b7-01"));
        store.record(&hub_request).unwrap();
        let before = usage_report_totals(&store);
        let verdicts_before = store.usage_verdicts(None).unwrap().len();

        assert_eq!(
            store
                .save_usage_report(&task_usage_report(trace_id, true), 10)
                .unwrap(),
            (1, 0)
        );

        assert_eq!(usage_report_totals(&store), before);
        assert_eq!(
            store.usage_verdicts(None).unwrap().len(),
            verdicts_before + 1
        );
    }

    #[test]
    fn native_only_usage_report_adds_once() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(
            "sqlite",
            Some(dir.path().join("native.db").to_str().unwrap()),
        )
        .unwrap();
        store.record(&sample_outcome()).unwrap();
        let before = usage_report_totals(&store);
        let report = TaskUsageReport {
            cost_usd: Some(0.25),
            ..task_usage_report("cccccccccccccccccccccccccccccccc", true)
        };

        store.save_usage_report(&report, 10).unwrap();
        store.save_usage_report(&report, 11).unwrap();

        assert_eq!(
            usage_report_totals(&store),
            (before.0 + 100, before.1 + 20, before.2 + 0.25, before.3 + 1)
        );
    }

    #[test]
    fn hub_usage_report_without_trace_retry_preserves_outcome_count() {
        let dir = tempfile::tempdir().unwrap();
        let store =
            Store::open("sqlite", Some(dir.path().join("hub.db").to_str().unwrap())).unwrap();
        let report = TaskUsageReport {
            source: "hub".to_owned(),
            harness: None,
            provider: None,
            tokens_in: 0,
            tokens_out: 0,
            cost_usd: Some(0.0),
            trace_id: None,
            ..task_usage_report("unused", true)
        };

        assert_eq!(store.save_usage_report(&report, 10).unwrap(), (1, 0));
        assert_eq!(store.save_usage_report(&report, 11).unwrap(), (1, 0));
        assert_eq!(usage_report_totals(&store), (0, 0, 0.0, 0));
        if let Store::Sqlite(conn) = &store {
            let count: i64 = conn
                .lock()
                .unwrap()
                .query_row("SELECT COUNT(*) FROM task_usage_reports", [], |row| {
                    row.get(0)
                })
                .unwrap();
            assert_eq!(count, 1);
        }
    }

    #[test]
    fn usage_report_retries_are_idempotent_and_corrections_move_the_score() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("outcomes.db");
        let store = Store::open("sqlite", Some(path.to_str().unwrap())).unwrap();
        let pass = task_usage_report("4bf92f3577b34da6a3ce929d0e0e4736", true);
        let trace_id = pass.trace_id.clone().unwrap();

        assert_eq!(store.save_usage_report(&pass, 10).unwrap(), (1, 0));
        assert_eq!(store.save_usage_report(&pass, 11).unwrap(), (1, 0));
        let failed = TaskUsageReport {
            passed: false,
            outcome: "fail".to_owned(),
            ..pass
        };
        assert_eq!(store.save_usage_report(&failed, 12).unwrap(), (0, 1));

        let reports = store.native_usage_outcomes(None).unwrap();
        assert_eq!(reports.len(), 1);
        assert_eq!(reports[0].status, 500);
        assert!(
            (store.native_usage_costs(None).unwrap()[&trace_id].unwrap() - 0.01).abs()
                < f64::EPSILON
        );
    }

    #[test]
    fn native_usage_is_merged_when_a_hub_request_has_the_same_trace() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("merged.db");
        let store = Store::open("sqlite", Some(path.to_str().unwrap())).unwrap();
        let trace_id = "4bf92f3577b34da6a3ce929d0e0e4736";
        store
            .save_usage_report(&task_usage_report(trace_id, true), 10)
            .unwrap();
        let mut hub_request = sample_outcome();
        hub_request.traceparent = Some(format!("00-{trace_id}-00f067aa0ba902b7-01"));
        store.record(&hub_request).unwrap();

        assert!(store.native_usage_outcomes(None).unwrap().is_empty());
        assert_eq!(store.usage_verdicts(None).unwrap().len(), 1);
    }

    #[test]
    fn role_check_rejects_values_outside_the_work_roles() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("role-check.db");
        let store = Store::open("sqlite", Some(path.to_str().unwrap())).unwrap();
        let mut bad = sample_outcome();
        bad.role = Some("janitor".into());
        assert!(store.record(&bad).is_err());
    }

    #[test]
    fn routed_by_prefix_keeps_only_matching_routes() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("prefix.db");
        let store = Store::open("sqlite", Some(path.to_str().unwrap())).unwrap();
        let mut smart = sample_outcome();
        smart.routed_by = Some("smart-auto:balance".into());
        let mut pinned = sample_outcome();
        pinned.routed_by = Some("pinned".into());
        store.record(&smart).unwrap();
        store.record(&pinned).unwrap();
        store.record(&sample_outcome()).unwrap();
        let filter = StatsFilter {
            routed_by_prefix: Some("smart-auto".into()),
            ..StatsFilter::default()
        };

        let outcomes = store.filtered_outcomes(&filter).unwrap();

        assert_eq!(outcomes.len(), 1);
        assert_eq!(outcomes[0].routed_by.as_deref(), Some("smart-auto:balance"));
    }

    #[test]
    fn sqlite_database_from_before_routed_by_gains_the_column_and_keeps_rows() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("before-routed.db");
        {
            let conn = rusqlite::Connection::open(&path).unwrap();
            conn.execute_batch(
                "CREATE TABLE requests (
                    id INTEGER PRIMARY KEY AUTOINCREMENT,
                    ts_ms INTEGER NOT NULL,
                    model TEXT NOT NULL,
                    profile TEXT NOT NULL,
                    status INTEGER NOT NULL,
                    latency_ms INTEGER NOT NULL,
                    tokens_in INTEGER NOT NULL,
                    tokens_out INTEGER NOT NULL,
                    ttft_ms INTEGER,
                    error TEXT,
                    client TEXT,
                    worker TEXT
                );
                INSERT INTO requests (ts_ms, model, profile, status, latency_ms, tokens_in, tokens_out)
                VALUES (1, 'openai/gpt-4o', 'openai', 200, 42, 5, 7);",
            )
            .unwrap();
        }
        let store = Store::open("sqlite", Some(path.to_str().unwrap())).unwrap();
        let outcomes = store.filtered_outcomes(&StatsFilter::default()).unwrap();
        assert_eq!(outcomes.len(), 1);
        assert_eq!(outcomes[0].routed_by, None);
    }

    #[test]
    fn request_shapes_table_older_than_stream_key_gains_the_column() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("old-shapes.db");
        {
            let conn = rusqlite::Connection::open(&path).unwrap();
            conn.execute_batch(
                "CREATE TABLE requests (
                    id INTEGER PRIMARY KEY AUTOINCREMENT, ts_ms INTEGER NOT NULL,
                    model TEXT NOT NULL, profile TEXT NOT NULL, status INTEGER NOT NULL,
                    latency_ms INTEGER NOT NULL, tokens_in INTEGER NOT NULL,
                    tokens_out INTEGER NOT NULL, ttft_ms INTEGER,
                    cache_read_tokens INTEGER NOT NULL DEFAULT 0,
                    cache_write_tokens INTEGER NOT NULL DEFAULT 0, worker TEXT
                 );
                 CREATE TABLE request_shapes (
                    request_id INTEGER PRIMARY KEY, system_chars INTEGER NOT NULL,
                    messages INTEGER NOT NULL, turn_start INTEGER NOT NULL,
                    tool_count INTEGER NOT NULL, tool_bytes INTEGER NOT NULL,
                    mcp_tool_count INTEGER NOT NULL, mcp_tool_bytes INTEGER NOT NULL,
                    deferred_listing_chars INTEGER, skills_listing_chars INTEGER,
                    claude_md_chars INTEGER, image_count INTEGER NOT NULL, project TEXT
                 );",
            )
            .unwrap();
        }
        let _store = Store::open("sqlite", Some(path.to_str().unwrap())).unwrap();
        let conn = rusqlite::Connection::open(&path).unwrap();
        let has_stream_key = conn
            .prepare("PRAGMA table_info(request_shapes)")
            .unwrap()
            .query_map([], |r| r.get::<_, String>(1))
            .unwrap()
            .filter_map(Result::ok)
            .any(|name| name == "stream_key");
        assert!(has_stream_key);
    }

    #[test]
    fn sqlite_errors_keep_the_failure_reason() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("t.db");
        let store = Store::open("sqlite", Some(path.to_str().unwrap())).unwrap();
        let mut failed = sample_outcome();
        failed.status = 400;
        failed.error = Some("exceeds the available context size".into());
        store.record(&failed).unwrap();
        let (total, recent) = store.errors(None).unwrap();
        assert_eq!(total, 1);
        assert_eq!(
            recent[0].row.error.as_deref(),
            Some("exceeds the available context size")
        );
    }

    #[test]
    fn two_haiku_requests_one_above_threshold_cost_is_sum_of_each_request() {
        use crate::configs::{LongContextTier, PriceCard, TokenRates};
        use std::collections::HashSet;
        use std::sync::Arc;

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("t.db");
        let store = Store::open("sqlite", Some(path.to_str().unwrap())).unwrap();
        for tokens_in in [50_000, 150_000] {
            let mut outcome = sample_outcome();
            outcome.profile = "copilot".into();
            outcome.model_key = "copilot/demo-long-model".into();
            outcome.tokens_in = tokens_in;
            outcome.tokens_out = 0;
            outcome.cache_read_tokens = 0;
            outcome.cache_write_tokens = 0;
            store.record(&outcome).unwrap();
        }
        let card = PriceCard {
            base: TokenRates {
                input_per_1m: 0.1,
                ..TokenRates::default()
            },
            long_context: Some(LongContextTier {
                threshold_tokens: 100_000,
                rates: TokenRates {
                    input_per_1m: 0.5,
                    ..TokenRates::default()
                },
            }),
        };
        let book = PricingBook {
            copilot_profiles: HashSet::from(["copilot".to_string()]),
            copilot_published: Arc::new(HashMap::from([("demo-long-model".to_string(), card)])),
            ..PricingBook::default()
        };
        let snap = store
            .stats(
                &StatsFilter {
                    since_ms: None,
                    profile: None,
                    model: None,
                    routed_by_prefix: None,
                    range_label: "all".into(),
                },
                &book,
            )
            .unwrap();
        let expected = (50_000.0 * 0.1 + 150_000.0 * 0.5) / 1_000_000.0;
        assert!((snap.overview.cost_usd - expected).abs() < 1e-12);
    }

    #[test]
    fn sqlite_stats_filter_by_profile() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("t.db");
        let store = Store::open("sqlite", Some(path.to_str().unwrap())).unwrap();
        store.record(&sample_outcome()).unwrap();
        let mut other = sample_outcome();
        other.profile = "anthropic".into();
        other.model_key = "anthropic/claude".into();
        store.record(&other).unwrap();
        let snap = store
            .stats(
                &StatsFilter {
                    since_ms: None,
                    profile: Some("openai".into()),
                    model: None,
                    routed_by_prefix: None,
                    range_label: "all".into(),
                },
                &PricingBook::default(),
            )
            .unwrap();
        assert_eq!(snap.overview.requests, 1);
        assert_eq!(snap.profiles[0].key, "openai");
        assert!(snap.overview.tokens_per_sec_avg > 0.0);
    }

    #[test]
    fn sqlite_errors_only_status_400_plus() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("t.db");
        let store = Store::open("sqlite", Some(path.to_str().unwrap())).unwrap();
        store.record(&sample_outcome()).unwrap();
        let mut failed = sample_outcome();
        failed.status = 502;
        failed.model_key = "openai/fail".into();
        store.record(&failed).unwrap();
        let (total, rows) = store.errors(None).unwrap();
        assert_eq!(total, 1);
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].row.status, 502);
        assert_eq!(rows[0].row.model, "openai/fail");
        assert_eq!(rows[0].resolved_ms, None);
    }

    #[test]
    fn sqlite_errors_mark_solved_and_reopen() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("t.db");
        let store = Store::open("sqlite", Some(path.to_str().unwrap())).unwrap();
        store.record(&sample_outcome()).unwrap();
        let mut failed = sample_outcome();
        failed.status = 502;
        store.record(&failed).unwrap();
        let (_, rows) = store.errors(None).unwrap();
        let id = rows[0].id.expect("sqlite rows carry ids");

        assert_eq!(
            store
                .set_errors_resolved(&[id], Some(1_700_000_000_000))
                .unwrap(),
            1
        );
        let (_, rows) = store.errors(None).unwrap();
        assert_eq!(rows[0].resolved_ms, Some(1_700_000_000_000));

        // A successful request id is not an error, so it cannot be marked.
        let ok_id: i64 = {
            let Store::Sqlite(conn) = &store else {
                unreachable!()
            };
            conn.lock()
                .unwrap()
                .query_row(
                    "SELECT id FROM requests WHERE status < 400 LIMIT 1",
                    [],
                    |r| r.get(0),
                )
                .unwrap()
        };
        assert_eq!(store.set_errors_resolved(&[ok_id], Some(1)).unwrap(), 0);

        assert_eq!(store.set_errors_resolved(&[id], None).unwrap(), 1);
        let (_, rows) = store.errors(None).unwrap();
        assert_eq!(rows[0].resolved_ms, None);
    }

    #[test]
    fn sqlite_recurring_error_reopens_after_solve() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("t.db");
        let store = Store::open("sqlite", Some(path.to_str().unwrap())).unwrap();
        let mut failed = sample_outcome();
        failed.status = 502;
        failed.error = Some("boom".into());
        store.record(&failed).unwrap();
        let (_, rows) = store.errors(None).unwrap();
        let first = rows[0].id.expect("sqlite rows carry ids");
        store.set_errors_resolved(&[first], Some(now_ms())).unwrap();

        // The same reason recurs after the solve: the newer row is open, the old one stays solved.
        std::thread::sleep(std::time::Duration::from_millis(5));
        store.record(&failed).unwrap();
        let (_, rows) = store.errors(None).unwrap();
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0].resolved_ms, None, "newer occurrence must be open");
        assert!(
            rows[1].resolved_ms.is_some(),
            "older occurrence stays solved"
        );
        assert_eq!(store.solved_error_count(None).unwrap(), 1);

        // Solving the newer occurrence covers the whole reason again.
        let second = rows[0].id.expect("sqlite rows carry ids");
        store
            .set_errors_resolved(&[second], Some(now_ms()))
            .unwrap();
        let (_, rows) = store.errors(None).unwrap();
        assert!(rows.iter().all(|r| r.resolved_ms.is_some()));
        assert_eq!(store.solved_error_count(None).unwrap(), 2);
    }

    #[test]
    fn sqlite_error_tallies_and_reasons_split_open_from_solved() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("t.db");
        let store = Store::open("sqlite", Some(path.to_str().unwrap())).unwrap();
        store.record(&sample_outcome()).unwrap();
        let mut failed = sample_outcome();
        failed.status = 413;
        failed.error = Some("Request Entity Too Large".into());
        store.record(&failed).unwrap();
        store.record(&failed).unwrap();
        failed.error = Some("other".into());
        store.record(&failed).unwrap();
        let (_, rows) = store.errors(None).unwrap();
        let other = rows[0].id.unwrap();
        store.set_errors_resolved(&[other], Some(now_ms())).unwrap();

        let tallies = store.error_tallies(None).unwrap();
        let too_large = tallies
            .iter()
            .find(|t| t.error.as_deref() == Some("Request Entity Too Large"))
            .unwrap();
        assert_eq!(
            (too_large.count, too_large.open, too_large.status),
            (2, 2, 413)
        );
        assert!(too_large.first_ts_ms <= too_large.last_ts_ms);
        assert_eq!(tallies.len(), 2);
        assert!(
            store
                .error_tallies(Some(now_ms() + 60_000))
                .unwrap()
                .is_empty()
        );

        let open = store.error_reasons(None, false).unwrap();
        let solved = store.error_reasons(Some(0), true).unwrap();
        assert_eq!(open.len(), 2);
        assert_eq!(solved, vec![(other, Some("other".into()), 413)]);
    }

    #[test]
    fn json_error_tallies_count_recent_rows_as_open() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("t.json");
        let store = Store::open("json", Some(path.to_str().unwrap())).unwrap();
        let mut failed = sample_outcome();
        failed.status = 500;
        store.record(&failed).unwrap();

        let tallies = store.error_tallies(None).unwrap();
        assert_eq!(tallies.len(), 1);
        assert_eq!((tallies[0].count, tallies[0].open), (1, 1));
        assert!(store.error_reasons(None, false).is_err());
    }

    #[test]
    fn sqlite_api_keys_crud() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("t.db");
        let store = Store::open("sqlite", Some(path.to_str().unwrap())).unwrap();
        let record = ApiKeyRecord {
            name: "ci".into(),
            key_hash: hash_key("sk-hub-abc"),
            masked: "sk-h...-abc".into(),
            enabled: true,
            created_ms: now_ms(),
        };
        store.insert_api_key(&record).unwrap();
        assert!(store.insert_api_key(&record).is_err());
        assert_eq!(store.list_api_keys().unwrap().len(), 1);
        store.delete_api_key("ci").unwrap();
        assert!(store.list_api_keys().unwrap().is_empty());
    }

    #[test]
    fn sqlite_alias_crud() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("t.db");
        let store = Store::open("sqlite", Some(path.to_str().unwrap())).unwrap();
        let record = AliasRecord {
            name: "opus".into(),
            target: "anthropic/claude-opus-4.5".into(),
            created_ms: 1,
            updated_ms: 1,
        };
        store.insert_alias(&record).unwrap();
        assert!(store.insert_alias(&record).is_err());
        assert_eq!(store.list_aliases().unwrap(), [record]);
        assert!(store.update_alias("opus", "openai/gpt-4o", 2).unwrap());
        assert!(!store.update_alias("missing", "openai/gpt-4o", 2).unwrap());
        let updated = store.list_aliases().unwrap();
        assert_eq!(updated[0].target, "openai/gpt-4o");
        assert_eq!(updated[0].updated_ms, 2);
        assert!(store.delete_alias("opus").unwrap());
        assert!(!store.delete_alias("opus").unwrap());
        assert!(store.list_aliases().unwrap().is_empty());
    }

    #[test]
    fn json_aliases_survive_reopen() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("aliases.json");
        let path = path.to_str().unwrap();
        {
            let store = Store::open("json", Some(path)).unwrap();
            store
                .insert_alias(&AliasRecord {
                    name: "opus".into(),
                    target: "anthropic/claude-opus-4.5".into(),
                    created_ms: 1,
                    updated_ms: 1,
                })
                .unwrap();
            assert!(store.update_alias("opus", "openai/gpt-4o", 2).unwrap());
        }
        let store = Store::open("json", Some(path)).unwrap();
        let aliases = store.list_aliases().unwrap();
        assert_eq!(aliases.len(), 1);
        assert_eq!(aliases[0].target, "openai/gpt-4o");
        assert!(store.delete_alias("opus").unwrap());
        assert!(store.list_aliases().unwrap().is_empty());
    }

    #[test]
    fn json_store_without_aliases_still_loads() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("old.json");
        std::fs::write(
            &path,
            r#"{"totals":{"requests":1,"errors":0,"tokens_in":0,"tokens_out":0,"cache_read_tokens":0,"cache_write_tokens":0},"recent":[],"api_keys":[]}"#,
        )
        .unwrap();
        let store = Store::open("json", Some(path.to_str().unwrap())).unwrap();
        assert!(store.list_aliases().unwrap().is_empty());
    }

    #[test]
    fn sqlite_rows_persist_real_cache_writes_and_label_the_uncached_fallback() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("writes.db");
        let store = Store::open("sqlite", Some(path.to_str().unwrap())).unwrap();
        let reported = RequestOutcome {
            tokens_in: 1_000,
            cache_read_tokens: 900,
            cache_write_tokens: 60,
            ..sample_outcome()
        };
        let unreported = RequestOutcome {
            tokens_in: 1_000,
            cache_read_tokens: 900,
            cache_write_tokens: 0,
            ..sample_outcome()
        };
        store.record(&reported).unwrap();
        store.record(&unreported).unwrap();
        let Store::Sqlite(conn) = &store else {
            panic!("sqlite store expected");
        };
        let guard = conn.lock().unwrap();
        let rows: Vec<(i64, String, i64)> = guard
            .prepare(
                "SELECT cache_write_tokens, cache_write_source, uncached_input_tokens
                 FROM requests ORDER BY id",
            )
            .unwrap()
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
            .unwrap()
            .map(Result::unwrap)
            .collect();
        assert_eq!(
            rows,
            vec![
                (60, "reported".to_owned(), 0),
                (0, "uncached_input".to_owned(), 100),
            ]
        );
    }

    #[test]
    fn sqlite_migration_adds_the_cache_write_label_columns_to_an_old_table() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("old.db");
        {
            let conn = Connection::open(&path).unwrap();
            conn.execute_batch(
                "CREATE TABLE requests (id INTEGER PRIMARY KEY AUTOINCREMENT, ts_ms INTEGER NOT NULL,
                 model TEXT NOT NULL, profile TEXT NOT NULL, status INTEGER NOT NULL,
                 latency_ms INTEGER NOT NULL, tokens_in INTEGER NOT NULL, tokens_out INTEGER NOT NULL);",
            )
            .unwrap();
        }
        let store = Store::open("sqlite", Some(path.to_str().unwrap())).unwrap();
        store.record(&sample_outcome()).unwrap();
        let Store::Sqlite(conn) = &store else {
            panic!("sqlite store expected");
        };
        let columns = table_columns(&conn.lock().unwrap(), "requests").unwrap();
        assert!(columns.iter().any(|c| c == "cache_write_source"));
        assert!(columns.iter().any(|c| c == "uncached_input_tokens"));
    }

    #[test]
    fn legacy_json_reclassifies_retained_warnings_once() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("legacy.json");
        let store = Store::open("json", path.to_str()).unwrap();
        let mut row = sample_outcome();
        row.status = 400;
        row.error = Some("Invalid model: old".into());
        store.record(&row).unwrap();
        drop(store);
        let mut saved: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        saved["totals"]["classified_warnings"] = false.into();
        saved["totals"]
            .as_object_mut()
            .unwrap()
            .remove("classified_payments");
        saved["totals"]["hidden_failures"] = 0.into();
        std::fs::write(&path, saved.to_string()).unwrap();
        let store = Store::open("json", path.to_str()).unwrap();
        assert_eq!(store.usage().unwrap().total_errors, 0);
        row.error = Some("invalid request".into());
        store.record(&row).unwrap();
        drop(store);
        let store = Store::open("json", path.to_str()).unwrap();
        assert_eq!(store.usage().unwrap().total_errors, 1);
        assert_eq!(store.errors(None).unwrap().0, 2);
    }

    #[test]
    fn payment_migration_only_hides_previously_counted_rows() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("history.json");
        let store = Store::open("json", path.to_str()).unwrap();
        let mut row = sample_outcome();
        for (status, reason) in [
            (402, "Payment required"),
            (404, "Provider returned error"),
            (400, "Model requires a non-empty 'tools' array"),
            (500, "Rate limit exceeded"),
            (402, "Budget exceeded"),
            (429, "Insufficient balance"),
            (400, "Bad request"),
        ] {
            row.status = status;
            row.error = Some(reason.into());
            store.record(&row).unwrap();
        }
        drop(store);
        let mut saved: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        saved["totals"]
            .as_object_mut()
            .unwrap()
            .remove("classified_payments");
        saved["totals"]["hidden_failures"] = 3.into();
        std::fs::write(&path, saved.to_string()).unwrap();
        let store = Store::open("json", path.to_str()).unwrap();
        assert_eq!(store.usage().unwrap().total_errors, 2);
        assert_eq!(store.errors(None).unwrap().0, 7);
    }

    #[test]
    fn warning_reset_survives_reopen_and_grouping() {
        for kind in ["sqlite", "json"] {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("history");
            let store = Store::open(kind, path.to_str()).unwrap();
            let mut row = sample_outcome();
            row.status = 429;
            store.record_with_reset(&row, Some(123_456)).unwrap();
            drop(store);
            let store = Store::open(kind, path.to_str()).unwrap();
            assert_eq!(store.errors(None).unwrap().1[0].row.reset_ms, Some(123_456));
            let groups = crate::services::error_signature::group_errors(
                &store.error_tallies(None).unwrap(),
                10,
            );
            assert_eq!(groups[0].reset_ms, Some(123_456));
        }
    }

    #[test]
    fn json_store_persists_across_reopen() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("s.json");
        let path_str = path.to_str().unwrap();
        {
            let store = Store::open("json", Some(path_str)).unwrap();
            store.record(&sample_outcome()).unwrap();
        }
        let store = Store::open("json", Some(path_str)).unwrap();
        let usage = store.usage().unwrap();
        assert_eq!(usage.total_requests, 1);
        assert_eq!(usage.recent[0].cache_write_tokens, 1);
    }

    fn catalog_round_trip(kind: &str, file: &str) {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(file);
        let path_str = path.to_str().unwrap();
        {
            let store = Store::open(kind, Some(path_str)).unwrap();
            store
                .save_model_catalog("copilot", &[serde_json::json!({"id": "old"})])
                .unwrap();
            store
                .save_model_catalog("copilot", &[serde_json::json!({"id": "claude-opus-5.5"})])
                .unwrap();
        }
        let store = Store::open(kind, Some(path_str)).unwrap();
        let catalogs = store.load_model_catalogs().unwrap();
        assert_eq!(catalogs.len(), 1);
        assert_eq!(
            catalogs["copilot"],
            [serde_json::json!({"id": "claude-opus-5.5"})]
        );
    }

    #[test]
    fn sqlite_model_catalog_survives_reopen_and_overwrites() {
        catalog_round_trip("sqlite", "t.db");
    }

    #[test]
    fn json_model_catalog_survives_reopen_and_overwrites() {
        catalog_round_trip("json", "s.json");
    }

    #[test]
    fn json_store_without_catalogs_still_loads() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("s.json");
        std::fs::write(&path, r#"{"totals":{"requests":3,"errors":0,"tokens_in":0,"tokens_out":0,"cache_read_tokens":0,"cache_write_tokens":0},"recent":[],"api_keys":[]}"#).unwrap();
        let store = Store::open("json", Some(path.to_str().unwrap())).unwrap();
        assert_eq!(store.usage().unwrap().total_requests, 3);
        assert!(store.load_model_catalogs().unwrap().is_empty());
    }

    fn limits_seed_without_replacing_learned(kind: &str, file: &str) {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(file);
        let path_str = path.to_str().unwrap();
        let learned = ModelLimit {
            limit: 150_000,
            source: LimitSource::Learned,
            learned_at: 5,
        };
        {
            let store = Store::open(kind, Some(path_str)).unwrap();
            store
                .seed_model_limits("copilot", &[("a", 100), ("b", 200)], 1)
                .unwrap();
            store.save_model_limit("copilot", "b", &learned).unwrap();
        }
        let store = Store::open(kind, Some(path_str)).unwrap();
        store
            .seed_model_limits("copilot", &[("a", 300), ("b", 400)], 2)
            .unwrap();
        let limits = &store.load_model_limits().unwrap()["copilot"];
        assert_eq!(limits["b"], learned);
        assert_eq!(limits["a"].limit, 300);
        assert_eq!(limits["a"].source, LimitSource::Seeded);
        assert_eq!(limits["a"].learned_at, 2);
    }

    #[test]
    fn sqlite_seeded_limits_never_replace_learned_ones() {
        limits_seed_without_replacing_learned("sqlite", "t.db");
    }

    #[test]
    fn json_seeded_limits_never_replace_learned_ones() {
        limits_seed_without_replacing_learned("json", "s.json");
    }

    fn body_fields_round_trip(kind: &str, file: &str) {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(file);
        let path_str = path.to_str().unwrap();
        {
            let store = Store::open(kind, Some(path_str)).unwrap();
            store
                .save_unsupported_body_field("copilot", "context_management", 1)
                .unwrap();
            store
                .save_unsupported_body_field("copilot", "messages.*.output_config", 2)
                .unwrap();
            store
                .save_unsupported_body_field("copilot", "context_management", 3)
                .unwrap();
        }
        let store = Store::open(kind, Some(path_str)).unwrap();
        let fields = store.load_unsupported_body_fields().unwrap();
        assert_eq!(fields.len(), 1);
        assert_eq!(
            fields["copilot"],
            ["context_management", "messages.*.output_config"]
        );
    }

    #[test]
    fn sqlite_unsupported_body_fields_survive_reopen_once_each() {
        body_fields_round_trip("sqlite", "t.db");
    }

    #[test]
    fn json_unsupported_body_fields_survive_reopen_once_each() {
        body_fields_round_trip("json", "s.json");
    }

    fn vision_refusals_round_trip(kind: &str, file: &str) {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(file);
        let path_str = path.to_str().unwrap();
        {
            let store = Store::open(kind, Some(path_str)).unwrap();
            store.save_vision_refusal("copilot", "gpt-4o", 1).unwrap();
            store.save_vision_refusal("copilot", "gpt-4o", 2).unwrap();
            store.save_vision_refusal("other", "mini", 3).unwrap();
        }
        let store = Store::open(kind, Some(path_str)).unwrap();
        let mut refusals = store.load_vision_refusals().unwrap();
        refusals.sort();
        assert_eq!(
            refusals,
            [
                ("copilot".to_string(), "gpt-4o".to_string()),
                ("other".to_string(), "mini".to_string()),
            ]
        );
    }

    fn media_texts_round_trip(kind: &str, file: &str) {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(file);
        let path_str = path.to_str().unwrap();
        {
            let store = Store::open(kind, Some(path_str)).unwrap();
            store
                .save_media_text("k1", "image", "local/v", "a cat", 1)
                .unwrap();
            store
                .save_media_text("k1", "image", "local/v", "a dog", 2)
                .unwrap();
            store
                .save_media_text("k2", "audio", "local/s", "hello", 3)
                .unwrap();
        }
        let store = Store::open(kind, Some(path_str)).unwrap();
        let found = store
            .load_media_texts(&["k1".to_owned(), "k3".to_owned(), "k2".to_owned()])
            .unwrap();
        assert_eq!(
            found,
            HashMap::from([
                ("k1".to_owned(), "a cat".to_owned()),
                ("k2".to_owned(), "hello".to_owned()),
            ])
        );
    }

    #[test]
    fn sqlite_media_texts_survive_reopen_and_keep_the_first_text() {
        media_texts_round_trip("sqlite", "t.db");
    }

    #[test]
    fn json_media_texts_survive_reopen_and_keep_the_first_text() {
        media_texts_round_trip("json", "s.json");
    }

    #[test]
    fn sqlite_image_refusals_survive_reopen() {
        vision_refusals_round_trip("sqlite", "t.db");
    }

    #[test]
    fn json_image_refusals_survive_reopen() {
        vision_refusals_round_trip("json", "s.json");
    }

    #[test]
    fn unknown_store_kind_errors() {
        assert!(Store::open("postgres", None).is_err());
    }

    fn selection_event(seq: u64, ts_ms: u64) -> SelectionEvent {
        use crate::schemas::selection_stage::SelectionStage;
        use crate::schemas::selection_state::SelectionState;

        SelectionEvent {
            seq,
            ts_ms,
            ..SelectionEvent::new(
                SelectionStage::Solver,
                SelectionState::Selected,
                "copilot/m",
            )
        }
    }

    fn seqs(events: &[SelectionEvent]) -> Vec<u64> {
        events.iter().map(|event| event.seq).collect()
    }

    fn selection_events_keep_the_newest_by_count(kind: &str, file: &str) {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(file);
        let path_str = path.to_str().unwrap();
        let now = 10 * MS_PER_DAY;
        let events: Vec<SelectionEvent> = (1..=5).map(|seq| selection_event(seq, now)).collect();
        {
            let store = Store::open(kind, Some(path_str)).unwrap();
            store.save_selection_events(&events[..3], now, 3).unwrap();
            store.save_selection_events(&events[3..], now, 3).unwrap();
        }
        let store = Store::open(kind, Some(path_str)).unwrap();

        assert_eq!(seqs(&store.load_selection_events(10).unwrap()), [3, 4, 5]);
        assert_eq!(seqs(&store.load_selection_events(2).unwrap()), [4, 5]);
    }

    fn selection_events_since_filter_by_time_and_seq(kind: &str, file: &str) {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(file);
        let store = Store::open(kind, Some(path.to_str().unwrap())).unwrap();
        let now = 10 * MS_PER_DAY;
        let events: Vec<SelectionEvent> = (1..=5).map(|seq| selection_event(seq, now)).collect();
        store.save_selection_events(&events, now, -1).unwrap();

        assert_eq!(
            seqs(&store.load_selection_events_since(0, 0, 10).unwrap()),
            [1, 2, 3, 4, 5]
        );
        assert_eq!(
            seqs(&store.load_selection_events_since(0, 3, 10).unwrap()),
            [4, 5]
        );
        assert_eq!(
            seqs(&store.load_selection_events_since(0, 0, 2).unwrap()),
            [1, 2]
        );
        assert!(
            store
                .load_selection_events_since(now + 1, 0, 10)
                .unwrap()
                .is_empty()
        );
    }

    #[test]
    fn sqlite_selection_events_since_filter_by_time_and_seq() {
        selection_events_since_filter_by_time_and_seq("sqlite", "t.db");
    }

    #[test]
    fn json_selection_events_since_filter_by_time_and_seq() {
        selection_events_since_filter_by_time_and_seq("json", "s.json");
    }

    #[test]
    fn sqlite_selection_events_keep_the_newest_by_count() {
        selection_events_keep_the_newest_by_count("sqlite", "t.db");
    }

    #[test]
    fn json_selection_events_keep_the_newest_by_count() {
        selection_events_keep_the_newest_by_count("json", "s.json");
    }

    fn selection_events_expire_by_age(kind: &str, file: &str) {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(file);
        let store = Store::open(kind, Some(path.to_str().unwrap())).unwrap();
        let now = 100 * MS_PER_DAY;
        let expired = now - SELECTION_RETENTION_MS - 1;

        store
            .save_selection_events(
                &[selection_event(1, expired), selection_event(2, now)],
                now,
                SELECTION_RETENTION_EVENTS,
            )
            .unwrap();

        assert_eq!(seqs(&store.load_selection_events(10).unwrap()), [2]);
    }

    #[test]
    fn sqlite_selection_events_expire_by_age() {
        selection_events_expire_by_age("sqlite", "t.db");
    }

    #[test]
    fn sqlite_selection_text_round_trips_prompt_then_answer() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("t.db");
        let store = Store::open("sqlite", Some(path.to_str().unwrap())).unwrap();
        let now = 100 * MS_PER_DAY;

        store
            .save_selection_prompt("att-1", now, "question")
            .unwrap();
        assert_eq!(
            store.load_selection_text("att-1").unwrap(),
            Some(("question".to_owned(), String::new()))
        );

        store.save_selection_answer("att-1", now, "reply").unwrap();
        assert_eq!(
            store.load_selection_text("att-1").unwrap(),
            Some(("question".to_owned(), "reply".to_owned()))
        );
        assert_eq!(store.load_selection_text("missing").unwrap(), None);
    }

    #[test]
    fn sqlite_selection_text_expires_by_age() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("t.db");
        let store = Store::open("sqlite", Some(path.to_str().unwrap())).unwrap();
        let now = 100 * MS_PER_DAY;
        let expired = now - SELECTION_RETENTION_MS - 1;

        store
            .save_selection_prompt("old", expired, "stale")
            .unwrap();
        store.save_selection_prompt("new", now, "fresh").unwrap();

        assert_eq!(store.load_selection_text("old").unwrap(), None);
        assert!(store.load_selection_text("new").unwrap().is_some());
    }

    #[test]
    fn json_store_refuses_selection_text() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("s.json");
        let store = Store::open("json", Some(path.to_str().unwrap())).unwrap();

        assert!(store.save_selection_prompt("a", 1, "x").is_err());
        assert!(store.load_selection_text("a").is_err());
    }

    #[test]
    fn json_selection_events_expire_by_age() {
        selection_events_expire_by_age("json", "s.json");
    }

    #[test]
    fn sqlite_database_from_before_selection_events_gains_the_tables() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("old.db");
        {
            let conn = rusqlite::Connection::open(&path).unwrap();
            conn.execute_batch(
                "CREATE TABLE requests (
                    id INTEGER PRIMARY KEY AUTOINCREMENT,
                    ts_ms INTEGER NOT NULL,
                    model TEXT NOT NULL,
                    profile TEXT NOT NULL,
                    status INTEGER NOT NULL,
                    latency_ms INTEGER NOT NULL,
                    tokens_in INTEGER NOT NULL,
                    tokens_out INTEGER NOT NULL,
                    ttft_ms INTEGER
                );",
            )
            .unwrap();
        }

        let store = Store::open("sqlite", Some(path.to_str().unwrap())).unwrap();
        assert!(store.load_selection_events(10).unwrap().is_empty());
        store
            .save_selection_events(&[selection_event(1, 5)], 5, 10)
            .unwrap();

        assert_eq!(seqs(&store.load_selection_events(10).unwrap()), [1]);
    }

    #[test]
    fn json_store_without_selection_fields_still_loads() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("old.json");
        std::fs::write(
            &path,
            r#"{"totals":{"requests":0,"errors":0,"tokens_in":0,"tokens_out":0,"cache_read_tokens":0,"cache_write_tokens":0},"recent":[],"api_keys":[]}"#,
        )
        .unwrap();
        let store = Store::open("json", Some(path.to_str().unwrap())).unwrap();

        assert!(store.load_selection_events(10).unwrap().is_empty());
        assert_eq!(store.install_salt("fresh").unwrap(), "fresh");
    }

    fn install_salt_survives_reopen(kind: &str, file: &str) {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(file);
        let path_str = path.to_str().unwrap();
        {
            let store = Store::open(kind, Some(path_str)).unwrap();
            assert_eq!(store.install_salt("first").unwrap(), "first");
        }
        let store = Store::open(kind, Some(path_str)).unwrap();

        assert_eq!(store.install_salt("second").unwrap(), "first");
    }

    #[test]
    fn install_settings_upsert_and_survive_reopen() {
        for (kind, file) in [("sqlite", "settings.db"), ("json", "settings.json")] {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join(file);
            let path = path.to_str().unwrap();
            {
                let store = Store::open(kind, Some(path)).unwrap();
                assert_eq!(store.install_setting("desktop").unwrap(), None, "{kind}");
                store.set_install_setting("desktop", "0").unwrap();
                store.set_install_setting("desktop", "1").unwrap();
                store.set_install_setting("other", "x").unwrap();
            }
            let store = Store::open(kind, Some(path)).unwrap();
            assert_eq!(
                store.install_setting("desktop").unwrap().as_deref(),
                Some("1"),
                "{kind}"
            );
            assert_eq!(
                store.install_setting("other").unwrap().as_deref(),
                Some("x"),
                "{kind}"
            );
            assert_eq!(store.install_salt("fresh").unwrap(), "fresh", "{kind}");
            assert_eq!(
                store.install_setting(INSTALL_SALT_NAME).unwrap().as_deref(),
                Some("fresh"),
                "{kind}"
            );
            store.set_install_setting(INSTALL_SALT_NAME, "set").unwrap();
            assert_eq!(store.install_salt("other").unwrap(), "set", "{kind}");
        }
    }

    #[test]
    fn json_store_without_install_settings_still_loads() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("old.json");
        std::fs::write(
            &path,
            r#"{"totals":{"requests":0,"errors":0,"tokens_in":0,"tokens_out":0,"cache_read_tokens":0,"cache_write_tokens":0},"recent":[],"api_keys":[],"install_salt":"s"}"#,
        )
        .unwrap();
        let store = Store::open("json", Some(path.to_str().unwrap())).unwrap();
        assert_eq!(store.install_setting("desktop").unwrap(), None);
        assert_eq!(store.install_salt("fresh").unwrap(), "s");
    }

    #[test]
    fn sqlite_install_salt_is_created_once() {
        install_salt_survives_reopen("sqlite", "t.db");
    }

    #[test]
    fn json_install_salt_is_created_once() {
        install_salt_survives_reopen("json", "s.json");
    }

    #[test]
    fn unknown_cost_stored_null_and_zero_preserved() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open("sqlite", Some(dir.path().join("n.db").to_str().unwrap())).unwrap();
        let unknown = TaskUsageReport {
            cost_usd: None,
            ..task_usage_report(&"a".repeat(32), true)
        };
        let zero = TaskUsageReport {
            cost_usd: Some(0.0),
            ..task_usage_report(&"b".repeat(32), true)
        };
        store.save_usage_report(&unknown, 10).unwrap();
        store.save_usage_report(&zero, 11).unwrap();
        let costs = store.native_usage_costs(None).unwrap();
        assert_eq!(costs[&"a".repeat(32)], None);
        assert_eq!(costs[&"b".repeat(32)], Some(0.0));
        let outcomes = store.native_usage_outcomes(None).unwrap();
        assert_eq!(outcomes.iter().map(|o| o.tokens_in).sum::<u64>(), 200);
    }

    #[test]
    fn usage_source_is_stored_and_independent_of_null_cost() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("src.db");
        let store = Store::open("sqlite", Some(path.to_str().unwrap())).unwrap();
        for (c, src, cost) in [
            ("a", Some("provider"), Some(0.0)),
            ("b", Some("absent"), None),
            ("c", Some("estimate"), None),
            ("d", None, Some(0.5)),
        ] {
            let r = TaskUsageReport {
                usage_source: src.map(str::to_owned),
                cost_usd: cost,
                ..task_usage_report(&c.repeat(32), true)
            };
            store.save_usage_report(&r, 10).unwrap();
        }
        drop(store);
        let conn = Connection::open(&path).unwrap();
        let got: Vec<(Option<String>, Option<f64>)> = conn
            .prepare("SELECT usage_source, cost_usd FROM task_usage_reports ORDER BY id")
            .unwrap()
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
            .unwrap()
            .map(Result::unwrap)
            .collect();
        assert_eq!(got[0], (Some("provider".into()), Some(0.0)));
        assert_eq!(got[1], (Some("absent".into()), None));
        assert_eq!(got[2], (Some("estimate".into()), None));
        assert_eq!(got[3], (None, Some(0.5)));
    }

    #[test]
    fn legacy_database_gets_null_usage_source_not_provider() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("legacy.db");
        {
            let store = Store::open("sqlite", Some(path.to_str().unwrap())).unwrap();
            store
                .save_usage_report(&task_usage_report(&"e".repeat(32), true), 10)
                .unwrap();
        }
        let conn = Connection::open(&path).unwrap();
        conn.execute_batch("ALTER TABLE task_usage_reports DROP COLUMN usage_source;")
            .unwrap();
        drop(conn);
        let _ = Store::open("sqlite", Some(path.to_str().unwrap())).unwrap();
        let conn = Connection::open(&path).unwrap();
        let v: Option<String> = conn
            .query_row("SELECT usage_source FROM task_usage_reports", [], |r| {
                r.get(0)
            })
            .unwrap();
        assert_eq!(v, None);
    }

    #[test]
    fn old_not_null_cost_database_migrates_keeping_rows() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("old.db");
        {
            let c = Connection::open(&path).unwrap();
            c.execute_batch("CREATE TABLE task_usage_reports (id INTEGER PRIMARY KEY AUTOINCREMENT, trace_id TEXT, source TEXT NOT NULL, harness TEXT, provider TEXT, model TEXT NOT NULL, tokens_in INTEGER NOT NULL, tokens_out INTEGER NOT NULL, cost_usd REAL NOT NULL, duration_ms INTEGER NOT NULL, passed INTEGER NOT NULL, outcome TEXT NOT NULL, data_policy TEXT, task_id TEXT NOT NULL, updated_ms INTEGER NOT NULL, CONSTRAINT ck_task_usage_reports_cost CHECK (cost_usd >= 0)); CREATE UNIQUE INDEX idx_task_usage_reports_trace ON task_usage_reports(trace_id) WHERE trace_id IS NOT NULL; INSERT INTO task_usage_reports VALUES (7,'cccccccccccccccccccccccccccccccc','native',NULL,NULL,'a/m',5,6,0.0,1,1,'pass',NULL,'t',9);").unwrap();
        }
        let store = Store::open("sqlite", Some(path.to_str().unwrap())).unwrap();
        let costs = store.native_usage_costs(None).unwrap();
        assert_eq!(costs["cccccccccccccccccccccccccccccccc"], Some(0.0));
        let report = TaskUsageReport {
            cost_usd: None,
            ..task_usage_report(&"d".repeat(32), true)
        };
        store.save_usage_report(&report, 20).unwrap();
        assert_eq!(
            store.native_usage_costs(None).unwrap()[&"d".repeat(32)],
            None
        );
        drop(store);
        Store::open("sqlite", Some(path.to_str().unwrap())).unwrap();
    }
}

#[cfg(test)]
#[allow(clippy::float_cmp, reason = "fixture costs are exact small integers")]
mod tier_role_tests {
    use super::*;
    use crate::configs::TokenRates;
    use crate::schemas::selection_stage::SelectionStage;
    use crate::schemas::selection_state::SelectionState;

    fn request(
        routed_by: Option<&str>,
        role: Option<&str>,
        attempt: Option<&str>,
    ) -> RequestOutcome {
        RequestOutcome {
            profile: "acme".into(),
            model_key: "acme/m".into(),
            status: 200,
            latency_ms: 1,
            ttft_ms: None,
            tokens_in: 1_000_000,
            tokens_out: 0,
            cache_read_tokens: 0,
            cache_write_tokens: 0,
            uncached_input_tokens: None,
            ts_ms: 0,
            error: None,
            session_id: None,
            client: None,
            worker: None,
            routed_by: routed_by.map(Into::into),
            attempt: attempt.map(Into::into),
            role: role.map(Into::into),
            data_policy: None,
            served_provider: None,
            traceparent: None,
            task_id: None,
            source: None,
        }
    }

    /// Each request costs $1 in this test, whatever its tokens.
    fn flat_dollar(_: &RequestOutcome) -> CostParts {
        CostParts {
            input: 1.0,
            ..CostParts::default()
        }
    }

    fn set(items: &[&str]) -> HashSet<String> {
        items.iter().map(|item| (*item).to_string()).collect()
    }

    #[test]
    fn groups_smart_auto_rows_by_tier_and_role_and_skips_other_routes() {
        let requests = [
            request(
                Some("smart-auto:balance"),
                Some("implementation"),
                Some("a1"),
            ),
            request(Some("smart-auto:balance"), None, Some("a2")),
            request(
                Some("smart-auto:balance"),
                Some("implementation"),
                Some("a3"),
            ),
            request(Some("smart-auto:intelligence"), Some("planning"), None),
            request(Some("pinned"), Some("implementation"), Some("a4")),
            request(Some("smart-auto:"), None, None),
            request(None, None, None),
        ];
        let rows = group_tier_role(&requests, flat_dollar, &set(&["a1"]), &HashMap::new());

        let keys: Vec<(&str, &str)> = rows
            .iter()
            .map(|row| (row.tier.as_str(), row.role.as_str()))
            .collect();
        assert_eq!(
            keys,
            [
                ("balance", "implementation"),
                ("balance", "unknown"),
                ("intelligence", "planning"),
            ]
        );
        assert_eq!(rows[0].requests, 2);
        assert_eq!(rows[0].cost_usd, 2.0);
        assert_eq!(rows[0].completed_attempts, 1);
        assert_eq!(rows[0].cost_per_completed_usd, Some(2.0));
        assert_eq!(rows[1].completed_attempts, 0);
        assert_eq!(rows[1].cost_per_completed_usd, None);
        assert_eq!(rows[2].requests, 1);
        assert_eq!(rows[2].completed_attempts, 0);
    }

    #[test]
    fn outcomes_count_each_attempt_once_per_group() {
        let requests = [
            request(Some("smart-auto:balance"), Some("validation"), Some("a1")),
            request(Some("smart-auto:balance"), Some("validation"), Some("a1")),
            request(Some("smart-auto:balance"), Some("validation"), Some("a2")),
            request(Some("smart-auto:balance"), Some("validation"), Some("a3")),
        ];
        let verdicts = HashMap::from([
            ("a1".to_string(), "tests_passed".to_string()),
            ("a2".to_string(), "tests_failed".to_string()),
            ("a9".to_string(), "review_passed".to_string()),
        ]);
        let rows = group_tier_role(&requests, flat_dollar, &set(&["a1", "a2", "a9"]), &verdicts);

        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].requests, 4);
        assert_eq!(rows[0].cost_usd, 4.0);
        assert_eq!(rows[0].completed_attempts, 2);
        assert_eq!(rows[0].cost_per_completed_usd, Some(2.0));
        assert_eq!(rows[0].outcomes.get("tests_passed"), Some(&1));
        assert_eq!(rows[0].outcomes.get("tests_failed"), Some(&1));
        assert_eq!(rows[0].outcomes.get("review_passed"), None);
    }

    #[test]
    fn group_row_serializes_null_cost_per_completed_without_completions() {
        let rows = group_tier_role(
            &[request(Some("smart-auto:balance"), None, None)],
            flat_dollar,
            &HashSet::new(),
            &HashMap::new(),
        );
        let json = serde_json::to_value(&rows).unwrap();
        assert!(json[0]["cost_per_completed_usd"].is_null());
        assert_eq!(json[0]["role"], "unknown");
        assert_eq!(json[0]["outcomes"], serde_json::json!({}));
    }

    #[test]
    fn attempt_outcome_precedence_keeps_the_strongest_source() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("outcomes.db");
        let store = Store::open("sqlite", Some(path.to_str().unwrap())).unwrap();
        let outcome = |code, source| AttemptOutcome { code, source };

        store
            .save_attempt_outcome(
                "a1",
                Some("w1"),
                &outcome(OutcomeCode::TestsFailed, OutcomeSource::Heuristic),
                1,
            )
            .unwrap();
        store
            .save_attempt_outcome(
                "a1",
                None,
                &outcome(OutcomeCode::TestsPassed, OutcomeSource::Heuristic),
                2,
            )
            .unwrap();
        store
            .save_attempt_outcome(
                "a1",
                None,
                &outcome(OutcomeCode::UserCorrected, OutcomeSource::Client),
                3,
            )
            .unwrap();
        store
            .save_attempt_outcome(
                "a1",
                None,
                &outcome(OutcomeCode::ReviewPassed, OutcomeSource::Review),
                4,
            )
            .unwrap();

        let loaded = store
            .load_attempt_outcomes(&["a1".to_string(), "missing".to_string()])
            .unwrap();
        assert_eq!(loaded.len(), 1);
        assert_eq!(
            loaded["a1"],
            outcome(OutcomeCode::UserCorrected, OutcomeSource::Client)
        );
        let Store::Sqlite(conn) = &store else {
            panic!("expected sqlite store");
        };
        let worker: Option<String> = conn
            .lock()
            .unwrap()
            .query_row(
                "SELECT worker FROM attempt_outcomes WHERE attempt = 'a1'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(worker.as_deref(), Some("w1"));
    }

    #[test]
    fn attempt_outcome_check_rejects_unknown_codes() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("outcomes-check.db");
        let store = Store::open("sqlite", Some(path.to_str().unwrap())).unwrap();
        let Store::Sqlite(conn) = &store else {
            panic!("expected sqlite store");
        };
        let inserted = conn.lock().unwrap().execute(
            "INSERT INTO attempt_outcomes (attempt, code, source, ts_ms) VALUES ('a', 'nope', 'client', 1)",
            [],
        );
        assert!(inserted.is_err());
    }

    #[test]
    fn json_store_keeps_no_attempt_outcomes() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("store.json");
        let store = Store::open("json", Some(path.to_str().unwrap())).unwrap();
        let outcome = AttemptOutcome {
            code: OutcomeCode::TestsPassed,
            source: OutcomeSource::Heuristic,
        };
        store.save_attempt_outcome("a1", None, &outcome, 1).unwrap();
        assert!(
            store
                .load_attempt_outcomes(&["a1".to_string()])
                .unwrap()
                .is_empty()
        );
    }

    #[test]
    fn solver_verdicts_credit_the_last_completed_solver() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("verdicts.db");
        let store = Store::open("sqlite", Some(path.to_str().unwrap())).unwrap();
        let outcome = |code| AttemptOutcome {
            code,
            source: OutcomeSource::Review,
        };
        store
            .save_attempt_outcome("a1", Some("w1"), &outcome(OutcomeCode::ReviewPassed), 10)
            .unwrap();
        store
            .save_attempt_outcome("a2", None, &outcome(OutcomeCode::ReviewRejected), 20)
            .unwrap();
        store
            .save_attempt_outcome("a3", None, &outcome(OutcomeCode::ReviewPassed), 30)
            .unwrap();
        store
            .save_attempt_outcome("old", None, &outcome(OutcomeCode::ReviewPassed), 1)
            .unwrap();
        let event = |seq: u64, attempt: &str, model: &str, stage, state| SelectionEvent {
            seq,
            ts_ms: 5,
            attempt: Some(attempt.into()),
            ..SelectionEvent::new(stage, state, model)
        };
        store
            .save_selection_events(
                &[
                    event(
                        1,
                        "a1",
                        "acme/first",
                        SelectionStage::Solver,
                        SelectionState::Completed,
                    ),
                    event(
                        2,
                        "a1",
                        "acme/last",
                        SelectionStage::Solver,
                        SelectionState::Completed,
                    ),
                    event(
                        3,
                        "a1",
                        "acme/judge",
                        SelectionStage::Judge,
                        SelectionState::Completed,
                    ),
                    event(
                        4,
                        "a2",
                        "acme/first",
                        SelectionStage::Solver,
                        SelectionState::Completed,
                    ),
                    event(
                        5,
                        "a3",
                        "acme/first",
                        SelectionStage::Solver,
                        SelectionState::Selected,
                    ),
                    event(
                        6,
                        "old",
                        "acme/first",
                        SelectionStage::Solver,
                        SelectionState::Completed,
                    ),
                ],
                5,
                -1,
            )
            .unwrap();

        let verdicts = store.solver_verdicts(Some(5)).unwrap();

        assert_eq!(
            verdicts,
            vec![
                SolverVerdict {
                    model: "acme/last".into(),
                    worker: Some("w1".into()),
                    passed: true,
                    ts_ms: 10,
                },
                SolverVerdict {
                    model: "acme/first".into(),
                    worker: None,
                    passed: false,
                    ts_ms: 20,
                },
            ]
        );
        let json = Store::open("json", Some(dir.path().join("s.json").to_str().unwrap())).unwrap();
        assert!(json.solver_verdicts(None).unwrap().is_empty());
    }

    #[test]
    fn sqlite_by_tier_role_joins_completed_solver_attempts_and_verdicts() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("tier.db");
        let store = Store::open("sqlite", Some(path.to_str().unwrap())).unwrap();
        let Store::Sqlite(conn) = &store else {
            panic!("expected sqlite store");
        };
        conn.lock()
            .unwrap()
            .execute_batch(
                "CREATE TABLE IF NOT EXISTS attempt_outcomes (
                    attempt TEXT PRIMARY KEY,
                    worker TEXT,
                    code TEXT NOT NULL,
                    source TEXT NOT NULL,
                    ts_ms INTEGER NOT NULL
                 );
                 INSERT INTO attempt_outcomes (attempt, worker, code, source, ts_ms)
                 VALUES ('a1', NULL, 'tests_passed', 'heuristic', 1),
                        ('a2', NULL, 'tests_failed', 'heuristic', 1);",
            )
            .unwrap();

        let book = PricingBook {
            global: TokenRates {
                input_per_1m: 2.0,
                ..TokenRates::default()
            },
            ..PricingBook::default()
        };
        for (routed_by, role, attempt) in [
            ("smart-auto:balance", Some("implementation"), "a1"),
            ("smart-auto:balance", Some("implementation"), "a4"),
            ("smart-auto:balance", None, "a2"),
            ("pinned", Some("implementation"), "a5"),
        ] {
            let mut row = request(Some(routed_by), role, Some(attempt));
            row.ts_ms = now_ms();
            store.record(&row).unwrap();
        }

        let now = now_ms();
        let event = |seq: u64, attempt: &str, stage, state| SelectionEvent {
            seq,
            ts_ms: now,
            attempt: Some(attempt.into()),
            ..SelectionEvent::new(stage, state, "acme/m")
        };
        store
            .save_selection_events(
                &[
                    event(1, "a1", SelectionStage::Solver, SelectionState::Completed),
                    event(2, "a2", SelectionStage::Solver, SelectionState::Completed),
                    event(3, "a4", SelectionStage::Solver, SelectionState::Selected),
                    event(4, "a4", SelectionStage::Judge, SelectionState::Completed),
                ],
                now,
                -1,
            )
            .unwrap();

        let filter = StatsFilter {
            range_label: "all".into(),
            ..StatsFilter::default()
        };
        let rows = store.by_tier_role(&filter, &book).unwrap();

        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0].tier, "balance");
        assert_eq!(rows[0].role, "implementation");
        assert_eq!(rows[0].requests, 2);
        assert!((rows[0].cost_usd - 4.0).abs() < 1e-9);
        assert_eq!(rows[0].completed_attempts, 1);
        assert_eq!(rows[0].outcomes.get("tests_passed"), Some(&1));
        assert!((rows[0].cost_per_completed_usd.unwrap() - 4.0).abs() < 1e-9);
        assert_eq!(rows[1].role, "unknown");
        assert_eq!(rows[1].completed_attempts, 1);
        assert_eq!(rows[1].outcomes.get("tests_failed"), Some(&1));

        let narrowed = store
            .by_tier_role(
                &StatsFilter {
                    since_ms: Some(now + 1),
                    ..filter
                },
                &book,
            )
            .unwrap();
        assert!(narrowed.is_empty());
    }

    #[test]
    fn json_store_has_no_tier_role_rows() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("tier.json");
        let store = Store::open("json", Some(path.to_str().unwrap())).unwrap();
        let mut row = request(
            Some("smart-auto:balance"),
            Some("implementation"),
            Some("a1"),
        );
        row.ts_ms = now_ms();
        store.record(&row).unwrap();

        let rows = store
            .by_tier_role(&StatsFilter::default(), &PricingBook::default())
            .unwrap();
        assert!(rows.is_empty());
    }
}
