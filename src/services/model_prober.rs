//! Probes the models of the keyed free providers with one tiny request each, so a model the key
//! cannot call is never chosen. The verdicts live in [`ProbeStore`](super::model_probe::ProbeStore).

use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::time::{Duration, Instant};

use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use crate::configs::ProfileConfig;
use crate::dependencies::state::AppState;
use crate::services::model_probe::{
    FIRST_PROBE_LIMIT_MS, ProbeEntry, ProbeState, SLOW_MS, classify, short_detail, tool_verdict,
};
use crate::services::provider_presets;
use crate::services::store::now_ms;
use crate::utils::time::elapsed_ms;

const CHAT_PATH: &str = "/chat/completions";
/// How often the loop looks for due probes.
const TICK: Duration = Duration::from_mins(5);
/// The wait before the first look, so the first model list is in.
const FIRST_DELAY: Duration = Duration::from_secs(30);
/// The pause between two probes of one provider.
pub const GAP: Duration = Duration::from_secs(1);
/// Providers probed at once.
const PROVIDERS_AT_ONCE: usize = 4;
/// The most requests one pass sends to one provider.
const MAX_PER_PASS: usize = 12;
const MIN_PER_PASS: usize = 3;
/// A pass stops on the second rate limit in a row.
const STOP_AFTER_RATE_LIMITS: u32 = 2;
const PROBE_MAX_TOKENS: u32 = 16;
const TOOL_PROBE_MAX_TOKENS: u32 = 48;
const BODY_CAP: usize = 16_384;

/// One model a pass may probe.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Candidate {
    pub qualified_id: String,
    pub model: String,
}

/// The profiles of keyed free providers that a probe may call.
#[must_use]
pub fn probe_profiles(state: &AppState) -> Vec<String> {
    state
        .config()
        .profiles
        .iter()
        .filter(|profile| is_probeable(profile))
        .map(|profile| profile.name.clone())
        .collect()
}

fn is_probeable(profile: &ProfileConfig) -> bool {
    profile.enabled
        && profile.copilot.is_none()
        && !profile.keys().is_empty()
        && profile
            .provider
            .as_deref()
            .is_some_and(|name| provider_presets::find(name).is_some())
}

/// The chat models of `profile` a free group may use: the same filter the group applies.
#[must_use]
pub fn candidates(state: &AppState, profile: &ProfileConfig) -> Vec<Candidate> {
    let prefix = format!("{}/", profile.name);
    let config = state.config();
    let mut found: Vec<Candidate> = state
        .model_descriptors()
        .iter()
        .filter(|descriptor| descriptor.profile == profile.name)
        .filter(|descriptor| crate::services::free_eligibility::fits_worker(descriptor))
        .filter_map(|descriptor| {
            let model = descriptor.qualified_id.strip_prefix(&prefix)?;
            let offered = profile.offers_free_group_model(model);
            (offered && !config.excludes_qualified(&descriptor.qualified_id)).then(|| Candidate {
                qualified_id: descriptor.qualified_id.clone(),
                model: model.to_owned(),
            })
        })
        .collect();
    // A provider such as Z.ai lists only paid models, so the free ones the profile names are
    // probed anyway: the answer (or the missing-package reason) is what the Setup card shows.
    for model in profile.static_models.iter().filter(|m| !m.contains('*')) {
        let qualified_id = format!("{prefix}{model}");
        if !found.iter().any(|c| c.qualified_id == qualified_id)
            && !config.excludes_qualified(&qualified_id)
        {
            found.push(Candidate {
                qualified_id,
                model: model.clone(),
            });
        }
    }
    found
}

/// The most requests one pass sends to `provider`: a provider with a small daily limit gets fewer.
#[must_use]
pub fn pass_cap(provider: Option<&str>) -> usize {
    let per_day = provider
        .and_then(provider_presets::find)
        .and_then(|preset| preset.requests_per_day);
    per_day.map_or(MAX_PER_PASS, |limit| {
        usize::try_from(limit / 20)
            .unwrap_or(MAX_PER_PASS)
            .clamp(MIN_PER_PASS, MAX_PER_PASS)
    })
}

/// A hash of the keys of `profile`, so a changed or added key is seen without storing a key.
#[must_use]
pub fn key_fingerprint(profile: &ProfileConfig) -> String {
    let mut hasher = Sha256::new();
    for key in profile.keys() {
        hasher.update(key.as_bytes());
        hasher.update([0]);
    }
    let mut out = String::new();
    for byte in &hasher.finalize()[..8] {
        let _ = write!(out, "{byte:02x}");
    }
    out
}

/// Models to probe in this pass: never probed first, then the oldest. Without `force` only those due.
fn pick(
    state: &AppState,
    all: Vec<Candidate>,
    force: bool,
    cap: usize,
    now: u64,
) -> Vec<Candidate> {
    let store = state.model_probes();
    let mut due: Vec<(Candidate, Option<u64>)> = all
        .into_iter()
        .filter_map(|candidate| {
            let entry = store.get(&candidate.qualified_id);
            let is_due = entry
                .as_ref()
                .is_none_or(|e| force || e.next_probe_ms <= now);
            is_due.then(|| {
                let seen = entry.map(|e| e.probed_at_ms);
                (candidate, seen)
            })
        })
        .collect();
    due.sort_by_key(|(_, seen)| *seen);
    due.into_iter().take(cap).map(|(c, _)| c).collect()
}

struct Reply {
    status: Option<u16>,
    body: String,
    elapsed_ms: u64,
}

async fn send(state: &AppState, profile: &ProfileConfig, body: &Value, limit_ms: u64) -> Reply {
    let started = Instant::now();
    let failed = |started: Instant| Reply {
        status: None,
        body: String::new(),
        elapsed_ms: elapsed_ms(started),
    };
    let Some(client) = state.client(&profile.name) else {
        return failed(started);
    };
    let payload = body.to_string().into_bytes();
    let mut headers = reqwest::header::HeaderMap::new();
    let Ok((base, bearer)) = crate::services::upstream_auth::resolve(
        state,
        &client,
        profile,
        CHAT_PATH,
        &payload,
        &mut headers,
    )
    .await
    else {
        return failed(started);
    };
    let mut request = client
        .post(format!("{base}{CHAT_PATH}"))
        .headers(headers)
        .header(reqwest::header::CONTENT_TYPE, "application/json")
        .timeout(Duration::from_millis(limit_ms))
        .body(payload);
    for (name, value) in &profile.extra_headers {
        request = request.header(name, value);
    }
    let Ok(response) = request.send().await else {
        return failed(started);
    };
    let status = response.status();
    crate::services::upstream_auth::invalidate_if_unauthorized(
        state,
        &profile.name,
        status,
        bearer.as_deref(),
    )
    .await;
    let bytes = response.bytes().await.unwrap_or_default();
    let end = bytes.len().min(BODY_CAP);
    Reply {
        status: Some(status.as_u16()),
        body: String::from_utf8_lossy(&bytes[..end]).into_owned(),
        elapsed_ms: elapsed_ms(started),
    }
}

fn chat_body(model: &str) -> Value {
    json!({
        "model": model,
        "messages": [{ "role": "user", "content": "Reply with the word ok." }],
        "max_tokens": PROBE_MAX_TOKENS,
        "stream": false,
    })
}

fn tool_body(model: &str) -> Value {
    json!({
        "model": model,
        "messages": [{ "role": "user", "content": "Call the get_time tool now." }],
        "max_tokens": TOOL_PROBE_MAX_TOKENS,
        "stream": false,
        "tools": [{
            "type": "function",
            "function": {
                "name": "get_time",
                "description": "Returns the current time.",
                "parameters": { "type": "object", "properties": {} },
            },
        }],
        "tool_choice": "auto",
    })
}

/// Probes one model: a chat request, then, when it answered, one request with a tool schema.
pub async fn probe_model(
    state: &AppState,
    profile: &ProfileConfig,
    candidate: &Candidate,
) -> ProbeEntry {
    let previous = state.model_probes().get(&candidate.qualified_id);
    let limit = if previous.is_none() {
        FIRST_PROBE_LIMIT_MS
    } else {
        SLOW_MS
    };
    let reply = send(state, profile, &chat_body(&candidate.model), limit).await;
    let verdict = classify(reply.status, &reply.body, reply.elapsed_ms);
    let (tools, detail) = if verdict == ProbeState::Works {
        let reply = send(state, profile, &tool_body(&candidate.model), SLOW_MS).await;
        (tool_verdict(reply.status, &reply.body), String::new())
    } else {
        (None, short_detail(&reply.body))
    };
    let entry = ProbeEntry::after(
        previous.as_ref(),
        verdict,
        reply.elapsed_ms,
        tools,
        &detail,
        now_ms(),
    );
    state
        .model_probes()
        .record(&candidate.qualified_id, entry.clone());
    entry
}

/// One pass over `profile`. Returns the number of models probed. A second pass on the same
/// profile waits for none: it returns 0 at once.
pub async fn probe_profile(
    state: &AppState,
    profile_name: &str,
    force: bool,
    gap: Duration,
) -> usize {
    let config = state.config();
    let Some(profile) = config.profile(profile_name).filter(|p| is_probeable(p)) else {
        return 0;
    };
    if !state.model_probes().begin(profile_name) {
        return 0;
    }
    let all = candidates(state, profile);
    let chosen = pick(
        state,
        all,
        force,
        pass_cap(profile.provider.as_deref()),
        now_ms(),
    );
    let mut sent = 0;
    let mut limited = 0;
    for candidate in &chosen {
        if sent > 0 {
            tokio::time::sleep(gap).await;
        }
        let entry = probe_model(state, profile, candidate).await;
        sent += 1;
        match entry.state {
            ProbeState::Auth => break,
            ProbeState::RateLimited => limited += 1,
            _ => limited = 0,
        }
        if limited >= STOP_AFTER_RATE_LIMITS {
            break;
        }
    }
    state.model_probes().end(profile_name);
    sent
}

/// One look at every keyed provider: a changed key probes it in full, otherwise only what is due.
/// Up to four providers run at once.
pub async fn run_due(state: &AppState, gap: Duration) {
    let semaphore = std::sync::Arc::new(tokio::sync::Semaphore::new(PROVIDERS_AT_ONCE));
    let mut tasks = tokio::task::JoinSet::new();
    for name in probe_profiles(state) {
        let config = state.config();
        let Some(profile) = config.profile(&name) else {
            continue;
        };
        if candidates(state, profile).is_empty() {
            continue;
        }
        let force = state
            .model_probes()
            .key_changed(&name, &key_fingerprint(profile));
        let state = state.clone();
        let semaphore = std::sync::Arc::clone(&semaphore);
        tasks.spawn(async move {
            let _permit = semaphore.acquire().await;
            probe_profile(&state, &name, force, gap).await
        });
    }
    while tasks.join_next().await.is_some() {}
}

/// Starts a forced pass in the background on `provider` (a preset name) or on every keyed
/// provider. Returns the profile names it started.
#[must_use]
pub fn start_now(state: &AppState, provider: Option<&str>) -> Vec<String> {
    let config = state.config();
    let names: Vec<String> = probe_profiles(state)
        .into_iter()
        .filter(|name| {
            config.profile(name).is_some_and(|p| {
                provider.is_none_or(|wanted| p.provider.as_deref() == Some(wanted))
            })
        })
        .filter(|name| !state.model_probes().is_running(name))
        .collect();
    for name in &names {
        let state = state.clone();
        let name = name.clone();
        tokio::spawn(async move { probe_profile(&state, &name, true, GAP).await });
    }
    names
}

/// Probes after a key is added or changed, and then whatever is due, until the process ends.
pub fn spawn_probe_loop(state: AppState) {
    tokio::spawn(async move {
        tokio::time::sleep(FIRST_DELAY).await;
        loop {
            run_due(&state, GAP).await;
            tokio::time::sleep(TICK).await;
        }
    });
}

/// What `/api/free/status` shows for the models of one profile.
#[must_use]
pub fn report(state: &AppState, profile: &ProfileConfig) -> Value {
    let now = now_ms();
    let store = state.model_probes();
    let rows: Vec<Value> = candidates(state, profile)
        .iter()
        .map(|candidate| match store.get(&candidate.qualified_id) {
            None => json!({
                "model": candidate.qualified_id,
                "state": "unprobed",
                "standing": "unprobed",
            }),
            Some(entry) => json!({
                "model": candidate.qualified_id,
                "state": entry.state,
                "standing": standing_name(entry.standing(now)),
                "latency_ms": entry.latency_ms,
                "tools": entry.tools,
                "probed_at_ms": entry.probed_at_ms,
                "failures": entry.failures,
                "quarantined_until_ms": entry.quarantined_until_ms.filter(|until| *until > now),
                "detail": entry.detail,
            }),
        })
        .collect();
    let count = |standing: &str| rows.iter().filter(|r| r["standing"] == standing).count();
    let verified = count("verified") + count("no_tools");
    let unprobed = count("unprobed");
    let probed = rows.len() - unprobed;
    let refused = rows.iter().any(|r| r["state"] == "auth");
    let none_working = verified == 0 && probed > 0 && (unprobed == 0 || refused);
    let verification = if verified > 0 {
        "verified"
    } else if none_working {
        "no_working_model"
    } else {
        "unprobed"
    };
    json!({
        "models_verified": rows,
        "candidate_count": rows.len(),
        "verified_count": verified,
        "probing": store.is_running(&profile.name),
        "verification": verification,
        "reason": none_working.then(|| dominant_reason(&rows)),
    })
}

fn standing_name(standing: crate::services::model_probe::Standing) -> &'static str {
    use crate::services::model_probe::Standing;
    match standing {
        Standing::Verified => "verified",
        Standing::Unprobed => "unprobed",
        Standing::NoTools => "no_tools",
        Standing::Unusable => "unusable",
    }
}

/// The failure most models share, the more actionable first on a tie.
fn dominant_reason(rows: &[Value]) -> Value {
    let priority = [
        ProbeState::Balance,
        ProbeState::NotEntitled,
        ProbeState::Auth,
        ProbeState::Overloaded,
        ProbeState::Timeout,
        ProbeState::RateLimited,
        ProbeState::Error,
    ];
    let mut counts: BTreeMap<usize, usize> = BTreeMap::new();
    for row in rows {
        let state: Option<ProbeState> = serde_json::from_value(row["state"].clone()).ok();
        if let Some(rank) = state.and_then(|s| priority.iter().position(|p| *p == s)) {
            *counts.entry(rank).or_default() += 1;
        }
    }
    let best = counts
        .iter()
        .max_by_key(|(rank, count)| (**count, std::cmp::Reverse(**rank)))
        .map(|(rank, _)| priority[*rank]);
    best.map_or(
        Value::Null,
        |state| json!({ "state": state, "text": state.reason() }),
    )
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;

    use wiremock::matchers::{body_partial_json, method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    use super::*;

    fn state_for(base: &str, provider: &str) -> AppState {
        let name = provider.to_ascii_uppercase();
        let vars: HashMap<String, String> = [
            ("LLM_HUB_PROFILES".to_owned(), provider.to_owned()),
            (format!("LLM_HUB_{name}_BASE_URL"), base.to_owned()),
            (format!("LLM_HUB_{name}_API_KEY"), "k".to_owned()),
            (format!("LLM_HUB_{name}_PROVIDER"), provider.to_owned()),
        ]
        .into_iter()
        .collect();
        let config = crate::configs::HubConfig::from_map(&vars).unwrap();
        let dir = tempfile::tempdir().unwrap().keep();
        let runtime = crate::HubRuntime::in_dir(&dir, vars);
        AppState::new_in(config, None, runtime).unwrap()
    }

    async fn serve_models(server: &MockServer, ids: &[&str]) {
        let data: Vec<Value> = ids.iter().map(|id| json!({ "id": id })).collect();
        Mock::given(method("GET"))
            .and(path("/models"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({ "data": data })))
            .mount(server)
            .await;
    }

    fn answer() -> ResponseTemplate {
        ResponseTemplate::new(200)
            .set_body_json(json!({ "choices": [{ "message": { "content": "ok" } }] }))
    }

    fn tool_answer() -> ResponseTemplate {
        ResponseTemplate::new(200)
            .set_body_json(json!({ "choices": [{ "message": { "tool_calls": [{ "id": "1" }] } }] }))
    }

    async fn model_ready(server: &MockServer, provider: &str, ids: &[&str]) -> AppState {
        serve_models(server, ids).await;
        let state = state_for(&server.uri(), provider);
        crate::routes::models::refresh_models(&state).await;
        state
    }

    #[tokio::test]
    async fn a_working_model_is_verified_with_latency_and_tool_support() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/chat/completions"))
            .and(body_partial_json(json!({ "tools": [{}] })))
            .respond_with(tool_answer())
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path("/chat/completions"))
            .respond_with(answer())
            .mount(&server)
            .await;
        let state = model_ready(&server, "groq", &["llama-3.3-70b"]).await;

        let sent = probe_profile(&state, "groq", false, Duration::ZERO).await;

        assert_eq!(sent, 1);
        let entry = state.model_probes().get("groq/llama-3.3-70b").unwrap();
        assert_eq!(entry.state, ProbeState::Works);
        assert_eq!(entry.tools, Some(true));
        let status = report(&state, state.config().profile("groq").unwrap());
        assert_eq!(status["verified_count"], 1);
        assert_eq!(status["verification"], "verified");
        assert_eq!(status["models_verified"][0]["state"], "works");
        assert_eq!(status["models_verified"][0]["tools"], true);
    }

    #[tokio::test]
    async fn the_probe_sends_max_tokens_16_and_one_request() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/chat/completions"))
            .and(body_partial_json(
                json!({ "max_tokens": 16, "model": "m1" }),
            ))
            .respond_with(
                ResponseTemplate::new(404).set_body_string("Function not found for account"),
            )
            .expect(1)
            .mount(&server)
            .await;
        let state = model_ready(&server, "nvidia", &["m1"]).await;

        probe_profile(&state, "nvidia", false, Duration::ZERO).await;

        let entry = state.model_probes().get("nvidia/m1").unwrap();
        assert_eq!(entry.state, ProbeState::NotEntitled);
        assert_eq!(entry.failures, 1);
        let status = report(&state, state.config().profile("nvidia").unwrap());
        assert_eq!(status["verification"], "no_working_model");
        assert_eq!(status["reason"]["state"], "not_entitled");
    }

    #[tokio::test]
    async fn a_fresh_verdict_is_not_probed_again_until_it_is_due_or_forced() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/chat/completions"))
            .respond_with(answer())
            .mount(&server)
            .await;
        let state = model_ready(&server, "groq", &["llama-3.3-70b"]).await;

        assert_eq!(
            probe_profile(&state, "groq", false, Duration::ZERO).await,
            1
        );
        assert_eq!(
            probe_profile(&state, "groq", false, Duration::ZERO).await,
            0
        );
        assert_eq!(probe_profile(&state, "groq", true, Duration::ZERO).await, 1);
    }

    #[tokio::test]
    async fn a_pass_stops_on_a_refused_key_and_on_two_rate_limits() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/chat/completions"))
            .respond_with(ResponseTemplate::new(401))
            .mount(&server)
            .await;
        let state = model_ready(&server, "groq", &["a-model", "b-model", "c-model"]).await;
        assert_eq!(
            probe_profile(&state, "groq", false, Duration::ZERO).await,
            1
        );

        let limited = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/chat/completions"))
            .respond_with(ResponseTemplate::new(429))
            .mount(&limited)
            .await;
        let state = model_ready(&limited, "groq", &["a-model", "b-model", "c-model"]).await;
        assert_eq!(
            probe_profile(&state, "groq", false, Duration::ZERO).await,
            2
        );
    }

    #[tokio::test]
    async fn named_free_models_are_probed_when_the_provider_lists_only_paid_ones() {
        let server = MockServer::start().await;
        let state = model_ready(&server, "groq", &["glm-5"]).await;
        let mut profile = state.config().profile("groq").unwrap().clone();
        profile.static_models = vec!["glm-4.7-flash".into()];
        let ids: Vec<String> = candidates(&state, &profile)
            .into_iter()
            .map(|c| c.model)
            .collect();
        assert_eq!(ids, vec!["glm-4.7-flash".to_owned()]);
    }

    #[tokio::test]
    async fn non_chat_models_and_unkeyed_providers_are_not_probed() {
        let server = MockServer::start().await;
        let state = model_ready(
            &server,
            "groq",
            &["whisper-large-v3", "text-embed-1", "chat-1"],
        )
        .await;
        let profile = state.config().profile("groq").unwrap().clone();
        let ids: Vec<String> = candidates(&state, &profile)
            .into_iter()
            .map(|c| c.model)
            .collect();
        assert_eq!(ids, vec!["chat-1".to_owned()]);
        assert_eq!(
            probe_profile(&state, "missing", true, Duration::ZERO).await,
            0
        );
    }

    #[tokio::test]
    async fn a_changed_key_forces_a_full_pass_once() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/chat/completions"))
            .respond_with(answer())
            .mount(&server)
            .await;
        let state = model_ready(&server, "groq", &["llama-3.3-70b"]).await;

        run_due(&state, Duration::ZERO).await;
        let first = state.model_probes().get("groq/llama-3.3-70b").unwrap();
        run_due(&state, Duration::ZERO).await;

        let second = state.model_probes().get("groq/llama-3.3-70b").unwrap();
        assert_eq!(first.probed_at_ms, second.probed_at_ms);
        let profile = state.config().profile("groq").unwrap().clone();
        assert_eq!(key_fingerprint(&profile).len(), 16);
        assert!(
            !state
                .model_probes()
                .key_changed("groq", &key_fingerprint(&profile))
        );
    }

    #[tokio::test]
    async fn start_now_runs_a_forced_pass_in_the_background() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/chat/completions"))
            .respond_with(answer())
            .mount(&server)
            .await;
        let state = model_ready(&server, "groq", &["llama-3.3-70b"]).await;

        assert_eq!(start_now(&state, Some("cohere")), Vec::<String>::new());
        assert_eq!(start_now(&state, Some("groq")), vec!["groq".to_owned()]);
        for _ in 0..100 {
            if state.model_probes().get("groq/llama-3.3-70b").is_some() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        assert!(state.model_probes().get("groq/llama-3.3-70b").is_some());
    }

    #[test]
    fn the_cap_follows_the_daily_limit() {
        assert_eq!(pass_cap(Some("openrouter-free")), 10);
        assert_eq!(pass_cap(Some("cerebras")), MAX_PER_PASS);
        assert_eq!(pass_cap(Some("zai")), MAX_PER_PASS);
        assert_eq!(pass_cap(None), MAX_PER_PASS);
    }

    #[test]
    fn the_reason_names_the_failure_most_models_share() {
        let rows = vec![
            json!({ "state": "balance" }),
            json!({ "state": "balance" }),
            json!({ "state": "overloaded" }),
        ];
        assert_eq!(dominant_reason(&rows)["state"], "balance");
        assert_eq!(dominant_reason(&[]), Value::Null);
    }
}
