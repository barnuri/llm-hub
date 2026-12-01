//! Background probe: fits prefill curves from request rows, reads llama-swap and runs the rules.
//! It never runs on the request path and never starts a stopped server.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use reqwest::StatusCode;
use serde::Deserialize;

use super::gate::{FingerprintEngine, fingerprint};
use super::llama_swap::{self, EffectiveFlags, RunningModel};
use super::prefill::{self, PrefillFit, PrefillSample};
use super::registry;
use super::rules::{self, ClientStats, RuleInput};
use crate::configs::ProfileConfig;
use crate::consts::KEEP_WARM_CLIENT;
use crate::dependencies::state::AppState;
use crate::schemas::notification::{
    FlagDiff, Notification, NotificationKind, NotificationSeverity, NotificationStatus,
};
use crate::services::local_serving::command::build_argv;
use crate::services::local_serving::gate_file::GateRecord;
use crate::services::local_serving::registry_rows::{Engine, RegistryRow, resolve_model_file};
use crate::services::stats::RequestOutcome;
use crate::services::store::{StatsFilter, now_ms};

/// The probe waits this long after boot before its first run.
pub const FIRST_DELAY: Duration = Duration::from_secs(30);

/// The probe runs once per this interval after the first run.
pub const INTERVAL: Duration = Duration::from_mins(5);

/// The probe reads request rows from this far back, in milliseconds (7 days).
const WINDOW_MS: u64 = 7 * 24 * 60 * 60 * 1_000;

/// The llama.cpp log line that says a model ignores `--cache-reuse`.
const CACHE_REUSE_UNSUPPORTED: &str = "cache_reuse is not supported";

/// The server flags the tuner rules read, with their short aliases.
const RULE_FLAGS: [&str; 5] = [
    "--cache-type-k",
    "-ctk",
    "--cache-type-v",
    "-ctv",
    "--cache-reuse",
];

/// nginx's "client closed request" status, which some proxies record for a cancelled call.
const CLIENT_CLOSED_REQUEST: u16 = 499;

/// Starts the loop: a first run after [`FIRST_DELAY`], then one per [`INTERVAL`]. Each tick reads
/// the live config, so `LLM_HUB_LOCAL_TUNER` takes effect without a restart.
pub fn spawn_probe_loop(state: AppState) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        tokio::time::sleep(FIRST_DELAY).await;
        let mut ticks = tokio::time::interval(INTERVAL);
        loop {
            ticks.tick().await;
            run_once(&state, now_ms()).await;
        }
    })
}

/// Runs one probe at `now_ms` and returns the notifications the inbox took. A failed read logs
/// at debug and drops only that piece of evidence.
pub async fn run_once(state: &AppState, now_ms: u64) -> Vec<Notification> {
    let config = state.config();
    if !config.local_tuner_enabled {
        return Vec::new();
    }
    let profiles: Vec<&ProfileConfig> = config
        .profiles
        .iter()
        .filter(|p| p.enabled && p.is_local())
        .collect();
    let names = profiles.iter().map(|p| p.name.clone()).collect();
    let evidence = read_store(state, names, now_ms.saturating_sub(WINDOW_MS)).await;
    let fits = fit_models(evidence.values().flat_map(|e| &e.rows));
    state.local_tuner().set_fits(fits.clone());
    let gate_records = read_gate_records(&profiles).await;
    state.local_tuner().set_gate_records(gate_records);

    let no_rows = ProfileRows::default();
    let mut raised = Vec::new();
    for profile in profiles {
        // HTTP reads never start a managed command, so a server another tool runs is probed too.
        let Some(client) = state.client(&profile.name) else {
            continue;
        };
        let rows = evidence.get(&profile.name).unwrap_or(&no_rows);
        let server = read_server(&client, llama_swap::root_of(&profile.base_url)).await;
        let models = models_of(&profile.name, rows, &server);
        let registry_ctx = read_registry_ctx(profile.tuner.registry.clone(), &models).await;
        let plain_ctx = server.plain_ctx.filter(|_| models.len() == 1);
        for model in &models {
            let ready = server.ready.get(model);
            let native_ctx = native_ctx(state, profile, model).await;
            let ctx = registry_ctx
                .get(model)
                .copied()
                .or_else(|| ready.and_then(|r| r.ctx))
                .or(native_ctx)
                .or(plain_ctx);
            let stream_stalled = stream_stalled(rows, &profile.name, model);
            let input = rule_input(
                profile,
                model,
                &RuleEvidence {
                    rows,
                    fits: &fits,
                    ready,
                    server: &server,
                    ctx,
                    stream_stalled,
                    gate_records: state.local_tuner().gate_records(),
                },
            );
            let mut found = rules::evaluate(&input, now_ms);
            if ready.is_none() {
                // Without the server's command line, a flag proposal would guess at the flags.
                found.retain(|n| n.diff.as_ref().is_none_or(|d| d.add.is_empty()));
            }
            for notification in found {
                let id_before = state
                    .notifier()
                    .get(&notification.id)
                    .map(|item| item.status);
                let Some(stored) = state.notifier().notify(notification) else {
                    continue;
                };
                raised.push(stored.clone());
                if id_before.is_none() && auto_approve_eligible(state, profile, &stored) {
                    auto_approve(state, stored).await;
                }
            }
        }
    }
    raised
}

fn auto_approve_eligible(
    state: &AppState,
    profile: &ProfileConfig,
    notification: &Notification,
) -> bool {
    notification.kind == NotificationKind::Proposal
        && notification.status == NotificationStatus::Pending
        && notification.rule.as_ref().is_some_and(|rule| {
            profile
                .tuner
                .auto_approve
                .iter()
                .any(|allowed| allowed == rule)
        })
        && (notification.rule.as_deref() == Some("gate_rerun")
            || notification
                .diff
                .as_ref()
                .is_some_and(diff_touches_only_registry_changes))
        && state.notifier().get(&notification.id).is_some_and(|item| {
            item.status == NotificationStatus::Pending && item.kind == NotificationKind::Proposal
        })
        && correctness_allows_auto_approval(state, profile, notification)
}

fn correctness_allows_auto_approval(
    state: &AppState,
    profile: &ProfileConfig,
    notification: &Notification,
) -> bool {
    let Some(model) = notification.model.as_deref() else {
        return false;
    };
    let qualified = format!("{}/{model}", profile.name);
    let current = state.local_tuner().gate_records();
    let engine = profile
        .local
        .as_ref()
        .and_then(|_| state.local_pool().rows(&profile.name))
        .and_then(|rows| {
            rows.iter()
                .find(|row| row.id == model)
                .map(|row| row.engine.as_str().to_owned())
        })
        .unwrap_or_else(|| "llama".to_owned());
    gate_allows_auto_approval(current.get(&format!("{qualified}/{engine}")))
}

fn gate_allows_auto_approval(record: Option<&GateRecord>) -> bool {
    record.is_none_or(|record| {
        record.reason.as_deref() != Some("incorrect_output")
            && record
                .metrics
                .as_ref()
                .and_then(|metrics| metrics.get("correctness"))
                .and_then(serde_json::Value::as_bool)
                != Some(false)
    })
}

fn diff_touches_only_registry_changes(diff: &FlagDiff) -> bool {
    !diff.add.is_empty() || !diff.remove.is_empty() || diff.ctx.is_some()
}

async fn auto_approve(state: &AppState, proposal: Notification) {
    let Some(rule) = proposal.rule.clone() else {
        return;
    };
    let Some(model) = proposal.model.clone() else {
        return;
    };
    let diff = proposal.diff.clone();
    let result = super::approve::approve(state, &proposal.id).await;
    let result_text = match &result {
        Ok(applied) => applied
            .result
            .clone()
            .unwrap_or_else(|| format!("status {:?}", applied.status)),
        Err(error) => error.to_string(),
    };
    let succeeded = result
        .as_ref()
        .is_ok_and(|applied| applied.status == NotificationStatus::Applied);
    let mut audit = Notification {
        id: format!("tuner:auto-approved:{}", proposal.id),
        kind: NotificationKind::Custom,
        source: rules::SOURCE.to_owned(),
        severity: if succeeded {
            NotificationSeverity::Info
        } else {
            NotificationSeverity::Warning
        },
        title: if succeeded {
            "Tuner proposal applied automatically".to_owned()
        } else {
            "Automatic tuner proposal failed".to_owned()
        },
        body: format!(
            "The tuner attempted rule {rule} automatically for model {model}. Flag diff: {}. Result: {result_text}",
            diff.as_ref().map_or_else(|| "none".to_owned(), format_diff)
        ),
        profile: proposal.profile,
        model: Some(model),
        rule: Some(rule),
        diff,
        actions: Vec::new(),
        status: NotificationStatus::Pending,
        created_ms: now_ms(),
        updated_ms: now_ms(),
        result: Some(result_text),
        muted: false,
    };
    audit.actions = Notification::default_actions(audit.kind);
    let _ = state.notifier().notify(audit);
}

fn format_diff(diff: &FlagDiff) -> String {
    let mut parts = Vec::new();
    if !diff.remove.is_empty() {
        parts.push(format!("remove {}", diff.remove.join(" ")));
    }
    if !diff.add.is_empty() {
        parts.push(format!("add {}", diff.add.join(" ")));
    }
    parts.join("; ")
}

/// Request rows and tool shares of one profile.
#[derive(Debug, Default)]
struct ProfileRows {
    /// Rows of the window, keep-warm pings removed.
    rows: Vec<RequestOutcome>,
    /// Qualified model to the share of its prompt bytes that are tool definitions.
    tool_share: HashMap<String, f64>,
}

/// What one profile's server said in this tick.
#[derive(Debug, Default)]
struct ServerEvidence {
    /// Ready llama-swap model to its flags and served context.
    ready: HashMap<String, ReadyModel>,
    /// The context of a plain llama-server that answers 404 on `/running`.
    plain_ctx: Option<u64>,
    /// True when the server log says a model ignores `--cache-reuse`.
    cache_reuse_unsupported: bool,
}

#[derive(Debug)]
struct ReadyModel {
    flags: EffectiveFlags,
    ctx: Option<u64>,
}

async fn read_store(
    state: &AppState,
    profiles: Vec<String>,
    since_ms: u64,
) -> HashMap<String, ProfileRows> {
    let state = state.clone();
    let read = tokio::task::spawn_blocking(move || {
        let Some(store) = state.store() else {
            return HashMap::new();
        };
        profiles
            .into_iter()
            .map(|name| {
                let filter = StatsFilter {
                    since_ms: Some(since_ms),
                    profile: Some(name.clone()),
                    ..StatsFilter::default()
                };
                let mut rows = store.filtered_outcomes(&filter).unwrap_or_else(|e| {
                    tracing::debug!("tuner probe cannot read rows of {name}: {e}");
                    Vec::new()
                });
                rows.retain(|r| r.client.as_deref() != Some(KEEP_WARM_CLIENT));
                let tool_share = store
                    .prompt_tool_share(&name, since_ms)
                    .unwrap_or_else(|e| {
                        tracing::debug!("tuner probe cannot read tool shares of {name}: {e}");
                        HashMap::new()
                    });
                (name, ProfileRows { rows, tool_share })
            })
            .collect()
    })
    .await;
    read.unwrap_or_else(|e| {
        tracing::debug!("tuner probe store read failed: {e}");
        HashMap::new()
    })
}

#[derive(Debug, Deserialize)]
struct KeepListRow {
    hub_model: String,
    engine: Option<String>,
    recommended: Option<bool>,
    excluded_reason: Option<String>,
}

fn read_excluded(gate_file: &Path) -> Vec<GateRecord> {
    let Some(directory) = gate_file.parent() else {
        return Vec::new();
    };
    let path = directory.join("keep-list.json");
    let Ok(text) = std::fs::read_to_string(path) else {
        return Vec::new();
    };
    parse_excluded(&text)
}

fn parse_excluded(text: &str) -> Vec<GateRecord> {
    let Ok(rows) = serde_json::from_str::<Vec<KeepListRow>>(text) else {
        return Vec::new();
    };
    rows.into_iter()
        .filter(|row| row.recommended == Some(false))
        .filter_map(|row| {
            let model = row.hub_model.strip_prefix("local/")?.to_owned();
            Some(GateRecord {
                model,
                verdict: "excluded".to_owned(),
                path: None,
                size: None,
                mtime: None,
                engine: row.engine,
                outcome: Some("final".to_owned()),
                stage: None,
                reason: Some("keep_list_excluded".to_owned()),
                fix_hint: None,
                recommended: Some(false),
                excluded_reason: row.excluded_reason,
                fingerprint: None,
                gate_version: None,
                implementation: Some("keep-list".to_owned()),
                metrics: None,
                started_ms: None,
            })
        })
        .collect()
}

async fn read_gate_records(profiles: &[&ProfileConfig]) -> HashMap<String, GateRecord> {
    let paths: Vec<_> = profiles
        .iter()
        .filter_map(|profile| {
            profile
                .local
                .as_ref()
                .map(|local| (profile.name.clone(), local.gate_file.clone()))
        })
        .collect();
    tokio::task::spawn_blocking(move || {
        let mut out = HashMap::new();
        for (profile, path) in paths {
            match std::fs::read_to_string(&path) {
                Ok(text) => {
                    for line in text.lines() {
                        let Ok(record) = serde_json::from_str::<GateRecord>(line) else {
                            continue;
                        };
                        let Some(engine) = record
                            .engine
                            .as_deref()
                            .or_else(|| (record.verdict == "pass").then_some("mistralrs"))
                        else {
                            continue;
                        };
                        out.insert(format!("{profile}/{}/{engine}", record.model), record);
                    }
                }
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                Err(error) => {
                    tracing::debug!(file = %path.display(), "tuner probe cannot read gate records: {error}");
                }
            }
            for excluded in read_excluded(&path) {
                let key = format!("{profile}/{}/keep-list", excluded.model);
                out.entry(key).or_insert(excluded);
            }
        }
        out
    })
    .await
    .unwrap_or_else(|error| {
        tracing::debug!("tuner probe gate read failed: {error}");
        HashMap::new()
    })
}

/// Fits each qualified model on its successful rows that measured a first byte.
fn fit_models<'a>(rows: impl Iterator<Item = &'a RequestOutcome>) -> HashMap<String, PrefillFit> {
    let mut samples: HashMap<&str, Vec<PrefillSample>> = HashMap::new();
    for row in rows.filter(|r| is_success(r.status) && r.cache_read_tokens == 0) {
        let Some(ttft_ms) = row.ttft_ms else {
            continue;
        };
        let tokens = crate::services::stats::uncached_input_for(row);
        if tokens == 0 {
            continue;
        }
        samples
            .entry(row.model_key.as_str())
            .or_default()
            .push(PrefillSample {
                tokens,
                prefill_ms: ttft_ms,
            });
    }
    samples
        .into_iter()
        .filter_map(|(model, samples)| prefill::fit(&samples).map(|fit| (model.to_owned(), fit)))
        .collect()
}

async fn read_server(client: &reqwest::Client, root: &str) -> ServerEvidence {
    let mut evidence = ServerEvidence::default();
    match llama_swap::running(client, root).await {
        Ok(running) => {
            for model in running.into_iter().filter(RunningModel::is_ready) {
                let ctx = match llama_swap::props(client, root, Some(&model.model)).await {
                    Ok(props) => props.n_ctx,
                    Err(e) => {
                        tracing::debug!("tuner probe cannot read props of {}: {e}", model.model);
                        None
                    }
                };
                let flags = EffectiveFlags::parse(&model.cmd);
                evidence
                    .ready
                    .insert(model.model, ReadyModel { flags, ctx });
            }
            if !evidence.ready.is_empty() {
                evidence.cache_reuse_unsupported =
                    llama_swap::log_mentions(client, root, CACHE_REUSE_UNSUPPORTED)
                        .await
                        .unwrap_or_else(|e| {
                            tracing::debug!("tuner probe cannot read logs of {root}: {e}");
                            false
                        });
            }
        }
        Err(e) if e.is_not_found() => match llama_swap::props(client, root, None).await {
            Ok(props) => evidence.plain_ctx = props.n_ctx,
            Err(e) => tracing::debug!("tuner probe cannot read props of {root}: {e}"),
        },
        Err(e) => tracing::debug!("tuner probe cannot read {root}/running: {e}"),
    }
    evidence
}

/// Bare model ids of `profile` seen in its rows or ready on its server, sorted.
fn models_of(profile: &str, rows: &ProfileRows, server: &ServerEvidence) -> BTreeSet<String> {
    let prefix = format!("{profile}/");
    rows.rows
        .iter()
        .filter_map(|r| r.model_key.strip_prefix(&prefix))
        .map(str::to_owned)
        .chain(server.ready.keys().cloned())
        .collect()
}

/// Registry ctx per model, read off the async runtime. Empty without a registry.
async fn read_registry_ctx(
    path: Option<PathBuf>,
    models: &BTreeSet<String>,
) -> HashMap<String, u64> {
    let Some(path) = path else {
        return HashMap::new();
    };
    let models = models.clone();
    tokio::task::spawn_blocking(move || {
        models
            .into_iter()
            .filter_map(|model| registry::ctx_of(&path, &model).map(|ctx| (model, ctx)))
            .collect()
    })
    .await
    .unwrap_or_else(|e| {
        tracing::debug!("tuner probe registry read failed: {e}");
        HashMap::new()
    })
}

fn stream_stalled(rows: &ProfileRows, profile: &str, model: &str) -> bool {
    let qualified = format!("{profile}/{model}");
    rows.rows
        .iter()
        .filter(|row| row.model_key == qualified)
        .filter(|row| is_success(row.status))
        .filter(|row| row.ttft_ms.is_none())
        .filter(|row| row.tokens_out == 0)
        .count()
        >= 3
}

async fn native_ctx(state: &AppState, profile: &ProfileConfig, model: &str) -> Option<u64> {
    let native = state
        .local_pool()
        .snapshot()
        .into_iter()
        .find(|candidate| candidate.profile == profile.name && candidate.id == model)?;
    let client = state.client(&profile.name)?;
    super::native::probe(&client, &native).await.ctx
}

struct RuleEvidence<'a> {
    rows: &'a ProfileRows,
    fits: &'a HashMap<String, PrefillFit>,
    ready: Option<&'a ReadyModel>,
    server: &'a ServerEvidence,
    ctx: Option<u64>,
    stream_stalled: bool,
    gate_records: Arc<HashMap<String, GateRecord>>,
}

fn rule_input(profile: &ProfileConfig, model: &str, evidence: &RuleEvidence<'_>) -> RuleInput {
    let qualified = format!("{}/{model}", profile.name);
    let configured_engine = state_row(profile, model)
        .map_or_else(|| "llama".to_owned(), |row| row.engine.as_str().to_owned());
    let gate_records = evidence
        .gate_records
        .iter()
        .filter_map(|(key, record)| {
            let prefix = format!("{qualified}/");
            key.strip_prefix(&prefix)
                .map(|engine| (engine.to_owned(), record.clone()))
        })
        .collect();
    let gate_fingerprints = current_gate_fingerprints(profile, model);
    let mut faster_models: Vec<(String, PrefillFit)> = evidence
        .fits
        .iter()
        .filter(|(name, _)| **name != qualified)
        .map(|(name, fit)| (name.clone(), *fit))
        .collect();
    faster_models.sort_by(|a, b| a.0.cmp(&b.0));
    RuleInput {
        profile: profile.name.clone(),
        model: model.to_owned(),
        budget_ms: budget_ms(profile),
        fit: evidence.fits.get(&qualified).copied(),
        flags: evidence
            .ready
            .map(|r| rule_flags(&r.flags))
            .unwrap_or_default(),
        cache_reuse_unsupported: evidence.ready.is_some()
            && evidence.server.cache_reuse_unsupported,
        ctx: evidence.ctx,
        tool_share: evidence.rows.tool_share.get(&qualified).copied(),
        clients: client_stats(
            evidence
                .rows
                .rows
                .iter()
                .filter(|r| r.model_key == qualified),
        ),
        faster_models,
        stream_stalled: evidence.stream_stalled,
        gate_records,
        gate_fingerprints,
        configured_engine,
    }
}

fn state_row(profile: &ProfileConfig, model: &str) -> Option<RegistryRow> {
    let local = profile.local.as_ref()?;
    crate::services::local_serving::registry_rows::read(&local.registry)
        .ok()?
        .into_iter()
        .find(|row| row.id == model)
}

fn current_gate_fingerprints(profile: &ProfileConfig, model: &str) -> HashMap<String, String> {
    let Some(local) = profile.local.as_ref() else {
        return HashMap::new();
    };
    let Some(row) = state_row(profile, model) else {
        return HashMap::new();
    };
    let Ok(model_file) = resolve_model_file(&row, &local.models_dir, &local.hf_cache) else {
        return HashMap::new();
    };
    [Engine::Llama, Engine::Mistralrs]
        .into_iter()
        .filter_map(|engine| {
            let mut candidate = row.clone();
            candidate.engine = engine;
            let mut config = local.clone();
            config.allow_ungated = true;
            let argv = build_argv(
                &candidate,
                &config,
                &model_file,
                1,
                std::env::var("HOME").ok().as_deref(),
            )
            .ok()?;
            let engine_path = PathBuf::from(argv.first()?);
            let value = match engine {
                Engine::Llama => fingerprint(
                    &candidate,
                    &argv,
                    1,
                    FingerprintEngine::Llama { path: &engine_path },
                    &model_file,
                ),
                Engine::Mistralrs => fingerprint(
                    &candidate,
                    &argv,
                    1,
                    FingerprintEngine::Mistralrs {
                        version: env!("CARGO_PKG_VERSION"),
                    },
                    &model_file,
                ),
            };
            value.ok().map(|value| (engine.as_str().to_owned(), value))
        })
        .collect()
}

/// The prefill guard budget, else the profile's first-byte limit, else its total timeout; 0 is none.
fn budget_ms(profile: &ProfileConfig) -> u64 {
    profile
        .tuner
        .prefill_guard
        .or(profile.first_byte_timeout_ms.filter(|ms| *ms > 0))
        .or(profile.timeout_ms)
        .unwrap_or(0)
}

/// The flags the rules read, copied out of the parsed command line.
fn rule_flags(flags: &EffectiveFlags) -> HashMap<String, Option<String>> {
    RULE_FLAGS
        .iter()
        .filter(|flag| flags.has(flag))
        .map(|flag| ((*flag).to_owned(), flags.get(flag).map(str::to_owned)))
        .collect()
}

/// One entry per client signature, sorted by client.
fn client_stats<'a>(rows: impl Iterator<Item = &'a RequestOutcome>) -> Vec<ClientStats> {
    let mut by_client: BTreeMap<&str, Vec<&RequestOutcome>> = BTreeMap::new();
    for row in rows {
        if let Some(client) = row.client.as_deref() {
            by_client.entry(client).or_default().push(row);
        }
    }
    by_client
        .into_iter()
        .map(|(client, rows)| {
            let failed = rows.iter().filter(|r| is_failed(r)).count();
            #[allow(
                clippy::cast_precision_loss,
                reason = "request counts stay far below 2^52"
            )]
            let failed_or_timeout_share = failed as f64 / rows.len() as f64;
            ClientStats {
                client: client.to_owned(),
                requests: rows.len() as u64,
                // A failed call reports no prompt tokens, so only counted prompts form the median.
                median_prompt_tokens: median(
                    rows.iter()
                        .map(|r| r.tokens_in)
                        .filter(|t| *t > 0)
                        .collect(),
                )
                .unwrap_or(0),
                median_ttft_ms: median(rows.iter().filter_map(|r| r.ttft_ms).collect()),
                failed_or_timeout_share,
            }
        })
        .collect()
}

fn is_success(status: u16) -> bool {
    StatusCode::from_u16(status).is_ok_and(|s| s.is_success())
}

/// A server error, a timeout, a cancelled call, or a success that sent nothing: the client gave
/// up before the first byte.
fn is_failed(row: &RequestOutcome) -> bool {
    let Ok(status) = StatusCode::from_u16(row.status) else {
        return false;
    };
    status.is_server_error()
        || status == StatusCode::REQUEST_TIMEOUT
        || status.as_u16() == CLIENT_CLOSED_REQUEST
        || (status.is_success() && row.ttft_ms.is_none() && row.tokens_out == 0)
}

/// The middle value, the upper one of the two for an even count; `None` when empty.
fn median(mut values: Vec<u64>) -> Option<u64> {
    if values.is_empty() {
        return None;
    }
    let mid = values.len() / 2;
    Some(*values.select_nth_unstable(mid).1)
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;

    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    use super::*;
    use crate::configs::HubConfig;
    use crate::services::fake_gh_cli::FakeGhCli;
    use crate::services::gh_cli::GhOutcome;
    use crate::services::memory_credential_store::MemoryCredentialStore;
    use crate::services::store::Store;

    const GEMMA_CMD: &str = "llama-server --model /m/gemma.gguf --ctx-size 65536 --cache-reuse 256";
    const Q8_CMD: &str = "llama-server --model /m/qwen.gguf -ctk q8_0 -ctv q8_0";

    fn state(vars: &[(&str, &str)], store: Option<Store>) -> AppState {
        let vars: HashMap<String, String> = vars
            .iter()
            .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
            .collect();
        AppState::with_seams(
            HubConfig::from_map(&vars).unwrap(),
            store,
            Arc::new(MemoryCredentialStore::default()),
            Arc::new(FakeGhCli::new(GhOutcome::NotInstalled)),
        )
        .unwrap()
    }

    fn row(model: &str, tokens_in: u64, ttft_ms: Option<u64>, status: u16) -> RequestOutcome {
        RequestOutcome {
            profile: "local".into(),
            model_key: format!("local/{model}"),
            status,
            ttft_ms,
            tokens_in,
            tokens_out: 10,
            client: Some("opencode/1.0".into()),
            ..RequestOutcome::default()
        }
    }

    /// Rows that fit gemma at 10 ms per token: 20k tokens need 200 s.
    fn seed_slow_gemma(store: &Store) {
        for tokens in [1_000, 1_500, 3_000, 6_000, 12_000] {
            store
                .record(&row("gemma", tokens, Some(tokens * 10), 200))
                .unwrap();
        }
        let mut warm = row("gemma", 50_000, Some(1), 200);
        warm.client = Some(KEEP_WARM_CLIENT.into());
        store.record(&warm).unwrap();
    }

    fn sqlite() -> (tempfile::TempDir, Store) {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open("sqlite", dir.path().join("hub.db").to_str()).unwrap();
        (dir, store)
    }

    async fn llama_swap(running: serde_json::Value, logs: &str) -> MockServer {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/running"))
            .respond_with(ResponseTemplate::new(200).set_body_json(running))
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/upstream/gemma/props"))
            .respond_with(ResponseTemplate::new(200).set_body_json(
                serde_json::json!({"default_generation_settings": {"n_ctx": 65536}}),
            ))
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/logs"))
            .respond_with(ResponseTemplate::new(200).set_body_string(logs.to_owned()))
            .mount(&server)
            .await;
        server
    }

    fn rules_of(found: &[Notification]) -> Vec<String> {
        let mut rules: Vec<String> = found.iter().filter_map(|n| n.rule.clone()).collect();
        rules.sort();
        rules
    }

    #[tokio::test]
    async fn ready_model_gets_flag_proposals_and_a_slow_fit_a_verdict() {
        let server = llama_swap(
            serde_json::json!({"running": [
                {"model": "gemma", "state": "ready", "cmd": GEMMA_CMD},
                {"model": "qwen", "state": "ready", "cmd": Q8_CMD},
                {"model": "llama", "state": "starting", "cmd": "llama-server"}
            ]}),
            "srv load: cache_reuse is not supported by this context",
        )
        .await;
        let (_dir, store) = sqlite();
        seed_slow_gemma(&store);
        let base = format!("{}/v1", server.uri());
        let state = state(
            &[
                ("LLM_HUB_PROFILES", "local"),
                ("LLM_HUB_LOCAL_BASE_URL", &base),
                ("LLM_HUB_LOCAL_PREFILL_GUARD", "60000"),
                ("LLM_HUB_LOCAL_TUNER", "true"),
                ("LLM_HUB_LOCAL_TUNER_AUTO_APPROVE", "off"),
            ],
            Some(store),
        );

        let found = run_once(&state, now_ms()).await;

        assert_eq!(
            rules_of(&found),
            [
                "cache_reuse_unsupported",
                "ctx_too_large",
                "does_not_fit",
                "kv_cache_q8"
            ]
        );
        assert!(found.iter().all(|n| n.model.as_deref() == Some("gemma")));
        let fit = state.local_tuner().fit("local/gemma").unwrap();
        assert!(!fit.low_confidence);
        assert!(fit.max_tokens_seen <= 12_000, "{fit:?}");
        assert_eq!(state.notifier().list().len(), 4);
        // A second tick keeps the same ids, so the inbox holds no duplicates.
        run_once(&state, now_ms() + 1).await;
        assert_eq!(state.notifier().list().len(), 4);
        let requests = server.received_requests().await.unwrap();
        assert!(
            requests
                .iter()
                .all(|r| r.url.path() != "/upstream/llama/props")
        );
    }

    #[tokio::test]
    async fn model_without_a_command_line_gets_no_flag_proposal() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/props"))
            .respond_with(ResponseTemplate::new(200).set_body_json(
                serde_json::json!({"default_generation_settings": {"n_ctx": 131_072}}),
            ))
            .mount(&server)
            .await;
        let (_dir, store) = sqlite();
        seed_slow_gemma(&store);
        let state = state(
            &[
                ("LLM_HUB_PROFILES", "local"),
                ("LLM_HUB_LOCAL_BASE_URL", &server.uri()),
                ("LLM_HUB_LOCAL_TIMEOUT_MS", "60000"),
                ("LLM_HUB_LOCAL_TUNER", "true"),
            ],
            Some(store),
        );

        let found = run_once(&state, now_ms()).await;

        assert_eq!(rules_of(&found), ["ctx_too_large", "does_not_fit"]);
        let ctx = found
            .iter()
            .find_map(|n| n.diff.as_ref().and_then(|d| d.old_ctx));
        assert_eq!(ctx, Some(131_072));
    }

    #[tokio::test]
    async fn cache_reuse_proposal_auto_applies_once_and_notifies() {
        let server = llama_swap(
            serde_json::json!({"running": [{"model": "gemma", "state": "ready", "cmd": "llama-server --model /m/gemma.gguf --cache-reuse 256 -ctk q8_0 -ctv q8_0"}]}),
            "cache_reuse is not supported by this context",
        )
        .await;
        let dir = tempfile::tempdir().unwrap();
        let registry = dir.path().join("models.txt");
        std::fs::write(
            &registry,
            "gemma|a|b|5|32768|Q4|--jinja --cache-reuse 256\n",
        )
        .unwrap();
        let base = format!("{}/v1", server.uri());
        let state = state(
            &[
                ("LLM_HUB_PROFILES", "local"),
                ("LLM_HUB_LOCAL_BASE_URL", &base),
                ("LLM_HUB_LOCAL_TUNER", "true"),
                ("LLM_HUB_LOCAL_TUNER_REGISTRY", registry.to_str().unwrap()),
            ],
            None,
        );

        run_once(&state, now_ms()).await;
        let first = std::fs::read_to_string(&registry).unwrap();
        assert!(
            first.contains("--cache-reuse 256 --cache-reuse 0"),
            "{first}"
        );
        assert_eq!(
            state
                .notifier()
                .get("tuner:cache_reuse_unsupported:local/gemma")
                .unwrap()
                .status,
            NotificationStatus::Applied
        );
        let audit = state
            .notifier()
            .list()
            .into_iter()
            .find(|item| item.id.starts_with("tuner:auto-approved:"))
            .unwrap();
        assert!(
            audit.body.contains("cache_reuse_unsupported"),
            "{}",
            audit.body
        );
        assert!(audit.body.contains("gemma"), "{}", audit.body);
        assert!(audit.body.contains("add --cache-reuse 0"), "{}", audit.body);

        run_once(&state, now_ms() + 1).await;
        let second = std::fs::read_to_string(&registry).unwrap();
        assert_eq!(first, second);
    }

    #[tokio::test]
    async fn registry_ctx_wins_over_the_server() {
        let server = llama_swap(
            serde_json::json!({"running": [{"model": "gemma", "state": "ready", "cmd": Q8_CMD}]}),
            "",
        )
        .await;
        let dir = tempfile::tempdir().unwrap();
        let registry = dir.path().join("models.txt");
        std::fs::write(&registry, "gemma|a|b|c|32768|d|--jinja\n").unwrap();
        let (_db, store) = sqlite();
        seed_slow_gemma(&store);
        let state = state(
            &[
                ("LLM_HUB_PROFILES", "local"),
                ("LLM_HUB_LOCAL_BASE_URL", &server.uri()),
                ("LLM_HUB_LOCAL_PREFILL_GUARD", "60000"),
                ("LLM_HUB_LOCAL_TUNER_REGISTRY", registry.to_str().unwrap()),
                ("LLM_HUB_LOCAL_TUNER", "true"),
            ],
            Some(store),
        );

        let found = run_once(&state, now_ms()).await;

        let old_ctx = found
            .iter()
            .find_map(|n| n.diff.as_ref().and_then(|d| d.old_ctx));
        assert_eq!(old_ctx, Some(32_768));
        assert!(!rules_of(&found).contains(&"kv_cache_q8".to_owned()));
    }

    #[tokio::test]
    async fn disabled_tuner_does_nothing() {
        let server = MockServer::start().await;
        let (_dir, store) = sqlite();
        seed_slow_gemma(&store);
        let state = state(
            &[
                ("LLM_HUB_PROFILES", "local"),
                ("LLM_HUB_LOCAL_BASE_URL", &server.uri()),
            ],
            Some(store),
        );

        assert!(run_once(&state, now_ms()).await.is_empty());
        assert_eq!(state.local_tuner().fit("local/gemma"), None);
        assert!(server.received_requests().await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn managed_profile_the_hub_did_not_start_is_still_probed() {
        let server = MockServer::start().await;
        let (_dir, store) = sqlite();
        seed_slow_gemma(&store);
        let state = state(
            &[
                ("LLM_HUB_PROFILES", "local"),
                ("LLM_HUB_LOCAL_BASE_URL", &server.uri()),
                ("LLM_HUB_LOCAL_COMMAND", "llama-swap --listen :0"),
                ("LLM_HUB_LOCAL_TIMEOUT_MS", "60000"),
                ("LLM_HUB_LOCAL_TUNER", "true"),
            ],
            Some(store),
        );

        run_once(&state, now_ms()).await;
        assert!(state.local_tuner().fit("local/gemma").is_some());
        assert!(!server.received_requests().await.unwrap().is_empty());
        assert!(!state.managed().is_running("local"));
    }

    #[tokio::test]
    async fn unreachable_server_and_no_store_raise_nothing() {
        let state = state(
            &[
                ("LLM_HUB_PROFILES", "local"),
                ("LLM_HUB_LOCAL_BASE_URL", "http://127.0.0.1:9"),
                ("LLM_HUB_LOCAL_TUNER", "true"),
            ],
            None,
        );

        assert!(run_once(&state, now_ms()).await.is_empty());
        assert_eq!(state.local_tuner().fit("local/gemma"), None);
    }

    #[tokio::test]
    async fn failed_props_and_logs_drop_only_that_evidence() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/running"))
            .respond_with(ResponseTemplate::new(200).set_body_json(
                serde_json::json!({"running": [{"model": "gemma", "state": "ready", "cmd": GEMMA_CMD}]}),
            ))
            .mount(&server)
            .await;
        let state = state(
            &[
                ("LLM_HUB_PROFILES", "local"),
                ("LLM_HUB_LOCAL_BASE_URL", &server.uri()),
                ("LLM_HUB_LOCAL_TUNER", "true"),
            ],
            None,
        );

        let found = run_once(&state, now_ms()).await;

        assert_eq!(rules_of(&found), ["kv_cache_q8"]);
    }

    #[tokio::test]
    async fn plain_server_without_props_raises_nothing() {
        let server = MockServer::start().await;
        let state = state(
            &[
                ("LLM_HUB_PROFILES", "local"),
                ("LLM_HUB_LOCAL_BASE_URL", &server.uri()),
                ("LLM_HUB_LOCAL_TUNER", "true"),
            ],
            None,
        );

        assert!(run_once(&state, now_ms()).await.is_empty());
    }

    #[test]
    fn excluded_keep_list_rows_are_visible_and_legacy_rows_are_ignored() {
        let records = parse_excluded(
            r#"[
                {"hub_model":"local/wrong","recommended":false,"excluded_reason":"off-topic"},
                {"hub_model":"local/kept","recommended":true},
                {"hub_model":"local/legacy"}
            ]"#,
        );

        assert_eq!(records.len(), 1);
        assert_eq!(records[0].model, "wrong");
        assert_eq!(records[0].verdict, "excluded");
        assert_eq!(records[0].recommended, Some(false));
        assert_eq!(records[0].excluded_reason.as_deref(), Some("off-topic"));
        assert!(parse_excluded("{").is_empty());
    }

    #[test]
    fn auto_approval_rejects_advisories_off_list_rules_and_non_flag_changes() {
        let profile = HubConfig::from_map(&HashMap::from([
            ("LLM_HUB_PROFILES".to_owned(), "local".to_owned()),
            (
                "LLM_HUB_LOCAL_BASE_URL".to_owned(),
                "http://127.0.0.1:9".to_owned(),
            ),
        ]))
        .unwrap()
        .profile("local")
        .unwrap()
        .clone();
        let state = state(&[], None);
        let proposal = |kind, rule: &str, diff| Notification {
            id: "tuner:test".into(),
            kind,
            source: rules::SOURCE.into(),
            severity: NotificationSeverity::Warning,
            title: "test".into(),
            body: "test".into(),
            profile: Some("local".into()),
            model: Some("gemma".into()),
            rule: Some(rule.into()),
            diff: Some(diff),
            actions: Notification::default_actions(kind),
            status: NotificationStatus::Pending,
            created_ms: 1,
            updated_ms: 1,
            result: None,
            muted: false,
        };
        let flag_diff = FlagDiff {
            add: vec!["--cache-reuse".into(), "0".into()],
            ..FlagDiff::default()
        };
        for notification in [
            proposal(
                NotificationKind::Advisory,
                "cache_reuse_unsupported",
                flag_diff.clone(),
            ),
            proposal(NotificationKind::Proposal, "kv_cache_q8", flag_diff.clone()),
            proposal(
                NotificationKind::Proposal,
                "cache_reuse_unsupported",
                FlagDiff::default(),
            ),
        ] {
            state.notifier().notify(notification.clone());
            assert!(!auto_approve_eligible(&state, &profile, &notification));
        }
    }

    #[test]
    fn incorrect_gate_output_blocks_auto_approval() {
        let mut record = GateRecord {
            model: "gemma".into(),
            verdict: "bad_config".into(),
            path: None,
            size: None,
            mtime: None,
            engine: Some("llama".into()),
            outcome: Some("final".into()),
            stage: Some("g2".into()),
            reason: Some("incorrect_output".into()),
            fix_hint: Some("use another model".into()),
            recommended: None,
            excluded_reason: None,
            fingerprint: None,
            gate_version: Some(1),
            implementation: Some("llm-hub".into()),
            metrics: Some(serde_json::json!({"correctness": false})),
            started_ms: None,
        };

        assert!(!gate_allows_auto_approval(Some(&record)));
        record.reason = None;
        assert!(!gate_allows_auto_approval(Some(&record)));
        record.metrics = Some(serde_json::json!({"correctness": true}));
        assert!(gate_allows_auto_approval(Some(&record)));
        assert!(gate_allows_auto_approval(None));
    }

    #[test]
    fn client_stats_group_by_signature_and_count_failures() {
        let mut rows = vec![
            row("gemma", 90_000, None, 200),
            row("gemma", 94_000, Some(300_000), 200),
            row("gemma", 98_000, None, 504),
            row("gemma", 1, None, 499),
        ];
        rows[0].tokens_out = 0;
        let mut bare = row("gemma", 20_000, Some(50_000), 200);
        bare.client = Some("pi/1.0".into());
        let mut anonymous = row("gemma", 5, Some(5), 200);
        anonymous.client = None;
        rows.push(bare);
        rows.push(anonymous);

        let stats = client_stats(rows.iter());

        assert_eq!(stats.len(), 2);
        assert_eq!(stats[0].client, "opencode/1.0");
        assert_eq!(stats[0].requests, 4);
        assert_eq!(stats[0].median_prompt_tokens, 94_000);
        assert_eq!(stats[0].median_ttft_ms, Some(300_000));
        assert!((stats[0].failed_or_timeout_share - 0.75).abs() < 1e-9);
        assert_eq!(stats[1].client, "pi/1.0");
        assert!(stats[1].failed_or_timeout_share.abs() < 1e-9);
    }

    #[test]
    fn client_stats_median_skips_failed_calls_without_prompt_tokens() {
        let rows = [
            row("gemma", 0, None, 502),
            row("gemma", 0, None, 502),
            row("gemma", 4_000, Some(900), 200),
        ];
        assert_eq!(client_stats(rows.iter())[0].median_prompt_tokens, 4_000);
        let failed_only = [row("gemma", 0, None, 502)];
        assert_eq!(client_stats(failed_only.iter())[0].median_prompt_tokens, 0);
    }

    #[test]
    fn budget_prefers_the_guard_then_first_byte_then_timeout() {
        let config = |vars: &[(&str, &str)]| {
            let mut all: HashMap<String, String> = [
                ("LLM_HUB_PROFILES", "local"),
                ("LLM_HUB_LOCAL_BASE_URL", "http://127.0.0.1:9"),
            ]
            .iter()
            .chain(vars)
            .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
            .collect();
            all.insert("LLM_HUB_LOCAL_TUNER".into(), "true".into());
            HubConfig::from_map(&all).unwrap()
        };
        let budget = |vars: &[(&str, &str)]| budget_ms(config(vars).profile("local").unwrap());
        assert_eq!(budget(&[]), 0);
        assert_eq!(budget(&[("LLM_HUB_LOCAL_TIMEOUT_MS", "9000")]), 9_000);
        assert_eq!(
            budget(&[
                ("LLM_HUB_LOCAL_TIMEOUT_MS", "9000"),
                ("LLM_HUB_LOCAL_FIRST_BYTE_TIMEOUT_MS", "0")
            ]),
            9_000
        );
        assert_eq!(
            budget(&[
                ("LLM_HUB_LOCAL_TIMEOUT_MS", "9000"),
                ("LLM_HUB_LOCAL_FIRST_BYTE_TIMEOUT_MS", "4000")
            ]),
            4_000
        );
        assert_eq!(
            budget(&[
                ("LLM_HUB_LOCAL_FIRST_BYTE_TIMEOUT_MS", "4000"),
                ("LLM_HUB_LOCAL_PREFILL_GUARD", "1000")
            ]),
            1_000
        );
    }

    #[test]
    fn rule_flags_keep_only_what_the_rules_read() {
        let flags = rule_flags(&EffectiveFlags::parse(
            "llama-server --jinja -ctk q8_0 --cache-type-v=f16 --cache-reuse",
        ));
        assert_eq!(
            flags,
            HashMap::from([
                ("-ctk".to_owned(), Some("q8_0".to_owned())),
                ("--cache-type-v".to_owned(), Some("f16".to_owned())),
                ("--cache-reuse".to_owned(), None),
            ])
        );
    }

    #[test]
    fn median_takes_the_middle_value() {
        assert_eq!(median(Vec::new()), None);
        assert_eq!(median(vec![3, 1, 2]), Some(2));
        assert_eq!(median(vec![4, 1, 3, 2]), Some(3));
    }

    #[test]
    fn fits_skip_failed_unmeasured_and_fully_cached_rows() {
        let mut cached = row("gemma", 4_000, Some(10), 200);
        cached.cache_read_tokens = 4_000;
        let rows = [
            row("gemma", 4_000, Some(40_000), 500),
            row("gemma", 4_000, None, 200),
            cached,
        ];
        assert!(fit_models(rows.iter()).is_empty());
    }

    #[test]
    fn cache_hit_rows_do_not_change_the_fit() {
        let rows = [
            row("gemma", 4_000, Some(1_000), 200),
            row("gemma", 8_000, Some(4_000), 200),
        ];
        let expected = fit_models(rows.iter()).get("local/gemma").copied().unwrap();
        let mut cached = row("gemma", 8_000, Some(1), 200);
        cached.cache_read_tokens = 4_000;
        let with_cache_hit = [
            row("gemma", 4_000, Some(1_000), 200),
            row("gemma", 8_000, Some(4_000), 200),
            cached,
        ];

        assert_eq!(
            fit_models(with_cache_hit.iter()).get("local/gemma"),
            Some(&expected)
        );
    }

    #[tokio::test]
    async fn loop_waits_for_its_first_delay() {
        let state = state(
            &[
                ("LLM_HUB_PROFILES", "local"),
                ("LLM_HUB_LOCAL_BASE_URL", "http://127.0.0.1:9"),
            ],
            None,
        );
        let handle = spawn_probe_loop(state);
        tokio::task::yield_now().await;
        assert!(!handle.is_finished());
        handle.abort();
    }
}
