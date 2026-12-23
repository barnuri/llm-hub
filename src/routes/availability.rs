//! Model availability per profile: what `OpenCode` can list now, what the hub hides and why, the
//! quota and the profile cooldown. A single-profile recheck can clear a funded budget cooldown.

use std::collections::HashSet;
use std::time::Instant;

use axum::Json;
use axum::extract::State;
use axum::response::{IntoResponse, Response};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use utoipa::ToSchema;

use crate::configs::ProfileConfig;
use crate::consts::COPILOT_USAGE_TTL;
use crate::dependencies::state::AppState;
use crate::routes::models::{available_models, listed_models, refresh_profile_models};
use crate::schemas::app_error::AppError;
use crate::schemas::error_body::ErrorBody;
use crate::schemas::hub_selector::HubSelector;
use crate::services::opencode_catalog;
use crate::services::profile_usage::{self, ProfileUsage, QuotaUnit, UsageKey};
use crate::services::quota::Verdict;
use crate::services::store::now_ms;

/// The cooldown reason prefix the hub writes when a profile ran out of credits.
const BUDGET_REASON_PREFIX: &str = "out of credits";

/// Body of the recheck.
#[derive(Debug, Deserialize, ToSchema)]
pub struct RecheckBody {
    /// One profile, or `null` for all.
    pub profile: Option<String>,
    /// Clear the profile's budget cooldown when a fresh quota read proves a positive budget.
    #[serde(default)]
    pub reset: bool,
}

/// A model the hub hides, with the reason.
#[derive(Debug, Serialize, ToSchema, PartialEq)]
pub struct HiddenModel {
    pub id: String,
    pub reason: String,
}

/// One quota line.
#[derive(Debug, Serialize, ToSchema, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct QuotaLine {
    pub unit: String,
    pub remaining: Option<f64>,
    pub limit: Option<f64>,
    pub reset_at: Option<String>,
}

/// A profile-wide cooldown.
#[derive(Debug, Serialize, ToSchema, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct CooldownInfo {
    pub reason: String,
    pub until_ms: u64,
    pub budget: bool,
}

/// Availability of one profile.
#[derive(Debug, Serialize, ToSchema)]
pub struct ProfileAvailability {
    pub profile: String,
    pub label: String,
    pub available: Vec<String>,
    pub hidden: Vec<HiddenModel>,
    pub quotas: Vec<QuotaLine>,
    pub cooldown: Option<CooldownInfo>,
    pub error: Option<String>,
}

/// The shared response of both routes.
#[derive(Debug, Serialize, ToSchema)]
pub struct AvailabilityBody {
    pub profiles: Vec<ProfileAvailability>,
}

/// `GET /api/models/availability`: from the cache only, never the network.
#[utoipa::path(get, path = "/api/models/availability", tag = "models", summary = "Model availability per profile", responses((status = 200, description = "Per profile: models OpenCode lists, hidden models with reasons, quota and cooldown.", body = AvailabilityBody), (status = 401, description = "Missing or invalid hub key.", body = ErrorBody)))]
pub async fn get_availability(State(state): State<AppState>) -> Json<AvailabilityBody> {
    Json(build(&state, &Notes::default()).await)
}

/// `POST /api/models/availability/recheck`: refreshes listings and quota reads, no model request.
#[utoipa::path(post, path = "/api/models/availability/recheck", tag = "models", summary = "Recheck model availability", request_body = RecheckBody, responses((status = 200, description = "The availability after the refresh.", body = AvailabilityBody), (status = 400, description = "reset without one explicit profile.", body = ErrorBody), (status = 404, description = "Unknown profile.", body = ErrorBody), (status = 401, description = "Missing or invalid hub key.", body = ErrorBody)))]
pub async fn recheck(State(state): State<AppState>, Json(body): Json<RecheckBody>) -> Response {
    let config = state.config();
    let targets: Vec<&ProfileConfig> = match &body.profile {
        Some(name) => match config
            .profiles
            .iter()
            .find(|p| p.enabled && &p.name == name)
        {
            Some(profile) => vec![profile],
            None => {
                return AppError::NotFound(format!("profile {name} is not enabled"))
                    .into_response();
            }
        },
        None => config.profiles.iter().filter(|p| p.enabled).collect(),
    };
    if body.reset && body.profile.is_none() {
        return AppError::BadRequest("reset needs one explicit profile".into()).into_response();
    }
    let seen = body
        .profile
        .as_deref()
        .and_then(|p| state.model_health().profile_cooldown(p, Instant::now()));
    let mut notes = Notes::default();
    for profile in targets {
        refresh_profile_models(&state, profile).await;
        let outcome = recheck_quota(&state, &config, profile, body.reset, seen.as_ref()).await;
        if let Err(why) = outcome {
            notes.0.push((profile.name.clone(), Err(why)));
        }
    }
    Json(build(&state, &notes).await).into_response()
}

/// A normal recheck can keep a cooldown. An explicit reset reports why it could not clear it.
async fn recheck_quota(
    state: &AppState,
    config: &crate::configs::HubConfig,
    profile: &ProfileConfig,
    reset: bool,
    seen: Option<&(Instant, String)>,
) -> Result<(), String> {
    let key = UsageKey::for_profile(config, &profile.name);
    let Some(key) = key else {
        return if reset {
            Err("reset refused: the profile has no quota source".into())
        } else {
            Ok(())
        };
    };
    let Some(client) = state.client(&profile.name) else {
        return Err("quota recheck failed: the profile has no client".into());
    };
    let fresh = profile_usage::refresh_now(state, &client, &profile.name, &key).await;
    if reset || (seen.is_some() && fresh.is_some()) {
        reset_budget(state, &profile.name, seen, fresh.as_deref(), reset)
    } else if fresh.is_none() {
        Err("quota recheck failed: showing the last reading, if any".into())
    } else {
        Ok(())
    }
}

/// Recheck outcomes by profile, shown in `error` when a step failed or the reset was refused.
#[derive(Default)]
struct Notes(Vec<(String, Result<(), String>)>);

/// Clears one budget cooldown when `fresh` proves every budget quota positive. Fails closed.
fn reset_budget(
    state: &AppState,
    profile: &str,
    seen: Option<&(Instant, String)>,
    fresh: Option<&ProfileUsage>,
    explicit: bool,
) -> Result<(), String> {
    let Some((until, reason)) = seen else {
        return Err("reset refused: no cooldown to clear".into());
    };
    if !reason.starts_with(BUDGET_REASON_PREFIX) {
        return if explicit {
            Err("reset refused: the cooldown is not a budget cooldown".into())
        } else {
            Ok(())
        };
    }
    let usage = fresh.ok_or("reset refused: the quota read failed")?;
    if !fresh_enough(usage, now_ms()) {
        return Err("reset refused: the quota read is stale".into());
    }
    if !budget_positive(usage) {
        return if explicit {
            Err("reset refused: no positive budget in the fresh quota".into())
        } else {
            Ok(())
        };
    }
    if state
        .model_health()
        .clear_profile_if(profile, *until, reason)
    {
        Ok(())
    } else {
        Err("reset refused: a newer block replaced the cooldown".into())
    }
}

fn fresh_enough(usage: &ProfileUsage, now: u64) -> bool {
    let ttl = u64::try_from(COPILOT_USAGE_TTL.as_millis()).unwrap_or(0);
    now.saturating_sub(usage.updated_at) < ttl
}

/// True when the usage has budget quotas (money or credits) and every one has more than zero left.
fn budget_positive(usage: &ProfileUsage) -> bool {
    let budgets: Vec<_> = usage
        .quotas
        .iter()
        .filter(|q| matches!(q.unit, QuotaUnit::Usd | QuotaUnit::Aic))
        .collect();
    !budgets.is_empty()
        && budgets.iter().all(|q| {
            q.remaining
                .is_some_and(|left| left.is_finite() && left > 0.0)
        })
}

async fn build(state: &AppState, notes: &Notes) -> AvailabilityBody {
    let config = state.config();
    let all = listed_models(state, true).await;
    let shown = available_models(state).await;
    let catalog =
        opencode_catalog::render(&shown, &config.opencode_context_caps, "http://localhost/v1");
    let rendered: HashSet<&str> = catalog["llm-hub"]["models"]
        .as_object()
        .map(|m| m.keys().map(String::as_str).collect())
        .unwrap_or_default();
    let (instant, now) = (Instant::now(), now_ms());
    let profiles = config
        .profiles
        .iter()
        .filter(|p| p.enabled)
        .map(|profile| {
            let mut out = ProfileAvailability {
                profile: profile.name.clone(),
                label: profile.label().to_owned(),
                available: Vec::new(),
                hidden: Vec::new(),
                quotas: Vec::new(),
                cooldown: None,
                error: None,
            };
            let cooled = state
                .model_health()
                .profile_cooldown(&profile.name, instant);
            if let Some((until, reason)) = &cooled {
                let left = u64::try_from(until.saturating_duration_since(instant).as_millis())
                    .unwrap_or(u64::MAX);
                out.cooldown = Some(CooldownInfo {
                    reason: reason.clone(),
                    until_ms: now.saturating_add(left),
                    budget: reason.starts_with(BUDGET_REASON_PREFIX),
                });
            }
            for model in all["data"].as_array().into_iter().flatten() {
                classify(
                    state,
                    profile,
                    model,
                    &rendered,
                    cooled.is_some(),
                    now,
                    &mut out,
                );
            }
            quota_lines(state, &config, profile, now, &mut out);
            if let Some((_, Err(why))) = notes.0.iter().find(|(name, _)| name == &profile.name) {
                out.error = Some(why.clone());
            }
            out
        })
        .collect();
    AvailabilityBody { profiles }
}

fn classify(
    state: &AppState,
    profile: &ProfileConfig,
    model: &Value,
    rendered: &HashSet<&str>,
    cooled: bool,
    now: u64,
    out: &mut ProfileAvailability,
) {
    let owner = model.get("owned_by").and_then(Value::as_str);
    let Some(id) = model.get("id").and_then(Value::as_str) else {
        return;
    };
    if owner != Some(profile.name.as_str()) || owner == Some(HubSelector::NAMESPACE) {
        return;
    }
    if rendered.contains(id) {
        out.available.push(id.to_owned());
        return;
    }
    let bare = id
        .strip_prefix(profile.name.as_str())
        .and_then(|rest| rest.strip_prefix('/'))
        .unwrap_or(id);
    let keys = profile.keys().len().max(1);
    let reason = if model.get("llm_hub_excluded").and_then(Value::as_bool) == Some(true) {
        "excluded by the profile's model policy".to_owned()
    } else if cooled {
        "the profile is cooling down: see cooldown".to_owned()
    } else if let Verdict::Skip { reason, .. } =
        state.quota().verdict(&profile.name, bare, keys, 1, now)
    {
        reason
    } else {
        "not in the OpenCode catalog".to_owned()
    };
    out.hidden.push(HiddenModel {
        id: id.to_owned(),
        reason,
    });
}

fn quota_lines(
    state: &AppState,
    config: &crate::configs::HubConfig,
    profile: &ProfileConfig,
    now: u64,
    out: &mut ProfileAvailability,
) {
    if UsageKey::for_profile(config, &profile.name).is_none() {
        return;
    }
    let Some(usage) = state.profile_usage().cached(&profile.name) else {
        out.error = Some("quota unavailable: no reading yet".into());
        return;
    };
    if !fresh_enough(&usage, now) {
        out.error = Some("quota stale: the last reading is older than its time limit".into());
    }
    out.quotas = usage
        .quotas
        .iter()
        .map(|q| QuotaLine {
            unit: format!("{:?}", q.unit).to_lowercase(),
            remaining: q.remaining,
            limit: Some(q.entitlement),
            reset_at: q.reset_date.clone(),
        })
        .collect();
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;
    use std::sync::Arc;
    use std::time::Duration;

    use serde_json::json;
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    use super::*;
    use crate::configs::HubConfig;
    use crate::services::fake_gh_cli::FakeGhCli;
    use crate::services::gh_cli::GhOutcome;
    use crate::services::memory_credential_store::MemoryCredentialStore;

    fn state(base: &str, extra: &[(&str, &str)]) -> AppState {
        let mut vars: HashMap<String, String> = [
            ("LLM_HUB_PROFILES", "gw,plain"),
            ("LLM_HUB_GW_BASE_URL", base),
            ("LLM_HUB_GW_API_KEY", "sk-bf-x"),
            ("LLM_HUB_PLAIN_BASE_URL", "http://127.0.0.1:9/v1"),
        ]
        .iter()
        .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
        .collect();
        vars.extend(
            extra
                .iter()
                .map(|(k, v)| ((*k).to_owned(), (*v).to_owned())),
        );
        let state = AppState::with_seams(
            HubConfig::from_map(&vars).unwrap(),
            None,
            Arc::new(MemoryCredentialStore::default()),
            Arc::new(FakeGhCli::new(GhOutcome::NotInstalled)),
        )
        .unwrap();
        state.set_model_cache(json!({"data": [
            {"id": "gw/a", "owned_by": "gw"},
            {"id": "gw/b", "owned_by": "gw"},
            {"id": "plain/p", "owned_by": "plain"},
        ]}));
        state
    }

    async fn gateway(max: f64, used: f64) -> MockServer {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/api/governance/virtual-keys/quota"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "budgets": [{"max_limit": max, "current_usage": used, "reset_duration": "1M"}],
            })))
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/v1/models"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({"data": [
                {"id": "a"}, {"id": "b"}]})))
            .mount(&server)
            .await;
        server
    }

    fn cool(state: &AppState, profile: &str, reason: &str) {
        state.model_health().cool_profile(
            profile,
            Duration::from_hours(1),
            reason.into(),
            Instant::now(),
        );
    }

    async fn post(state: &AppState, profile: Option<&str>, reset: bool) -> Response {
        recheck(
            State(state.clone()),
            Json(RecheckBody {
                profile: profile.map(str::to_owned),
                reset,
            }),
        )
        .await
    }

    async fn body_of(response: Response) -> Value {
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        serde_json::from_slice(&bytes).unwrap()
    }

    fn row<'a>(body: &'a Value, profile: &str) -> &'a Value {
        body["profiles"]
            .as_array()
            .unwrap()
            .iter()
            .find(|p| p["profile"] == profile)
            .unwrap()
    }

    #[tokio::test]
    async fn get_matches_the_opencode_catalog_and_hides_with_reasons() {
        let state = state(
            "http://127.0.0.1:9/v1",
            &[("LLM_HUB_GW_EXCLUDE_MODELS", "b")],
        );
        let Json(got) = get_availability(State(state.clone())).await;
        let got = serde_json::to_value(got).unwrap();
        let gw = row(&got, "gw");
        assert_eq!(gw["available"], json!(["gw/a"]));
        assert_eq!(gw["hidden"][0]["id"], "gw/b");
        assert!(
            gw["hidden"][0]["reason"]
                .as_str()
                .unwrap()
                .contains("policy")
        );
        let shown = available_models(&state).await;
        let catalog =
            opencode_catalog::render(&shown, &state.config().opencode_context_caps, "http://h/v1");
        let mut ids: Vec<&str> = catalog["llm-hub"]["models"]
            .as_object()
            .unwrap()
            .keys()
            .map(String::as_str)
            .collect();
        let mut listed: Vec<String> = got["profiles"]
            .as_array()
            .unwrap()
            .iter()
            .flat_map(|p| {
                p["available"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .map(|v| v.as_str().unwrap().to_owned())
            })
            .collect();
        ids.sort_unstable();
        listed.sort();
        assert_eq!(ids, listed);
    }

    #[tokio::test]
    async fn get_reports_a_budget_cooldown_and_hides_every_model() {
        let state = state("http://127.0.0.1:9/v1", &[]);
        cool(&state, "gw", "out of credits: empty");
        let Json(got) = get_availability(State(state)).await;
        let got = serde_json::to_value(got).unwrap();
        let gw = row(&got, "gw");
        assert_eq!(gw["available"], json!([]));
        assert_eq!(gw["hidden"].as_array().unwrap().len(), 2);
        assert_eq!(gw["cooldown"]["budget"], true);
        assert_eq!(row(&got, "plain")["cooldown"], Value::Null);
    }

    #[tokio::test]
    async fn reset_with_a_fresh_positive_budget_clears_only_that_profile() {
        let server = gateway(100.0, 40.0).await;
        let state = state(&format!("{}/v1", server.uri()), &[]);
        cool(&state, "gw", "out of credits: empty");
        cool(&state, "plain", "out of credits: empty");
        let got = body_of(post(&state, Some("gw"), true).await).await;
        assert_eq!(row(&got, "gw")["cooldown"], Value::Null);
        assert_eq!(row(&got, "gw")["quotas"][0]["unit"], "usd");
        assert!(row(&got, "plain")["cooldown"].is_object());
    }

    #[tokio::test]
    async fn reset_fails_closed_on_zero_error_and_non_budget_cooldowns() {
        let zero = gateway(100.0, 100.0).await;
        let state = state(&format!("{}/v1", zero.uri()), &[]);
        cool(&state, "gw", "out of credits: empty");
        let got = body_of(post(&state, Some("gw"), true).await).await;
        assert!(row(&got, "gw")["cooldown"].is_object());
        assert!(
            row(&got, "gw")["error"]
                .as_str()
                .unwrap()
                .contains("refused")
        );

        let down = MockServer::start().await;
        Mock::given(method("GET"))
            .respond_with(ResponseTemplate::new(500))
            .mount(&down)
            .await;
        let state = self::state(&format!("{}/v1", down.uri()), &[]);
        cool(&state, "gw", "out of credits: empty");
        let got = body_of(post(&state, Some("gw"), true).await).await;
        assert!(row(&got, "gw")["cooldown"].is_object());

        let ok = gateway(100.0, 1.0).await;
        let state = self::state(&format!("{}/v1", ok.uri()), &[]);
        cool(&state, "gw", "rate limited: retry");
        let got = body_of(post(&state, Some("gw"), true).await).await;
        assert!(row(&got, "gw")["cooldown"].is_object());
    }

    #[tokio::test]
    async fn reset_keeps_exclusions_and_rejects_all_or_unknown() {
        let server = gateway(100.0, 1.0).await;
        let state = state(
            &format!("{}/v1", server.uri()),
            &[("LLM_HUB_GW_EXCLUDE_MODELS", "b")],
        );
        cool(&state, "gw", "out of credits: empty");
        let got = body_of(post(&state, Some("gw"), true).await).await;
        assert_eq!(row(&got, "gw")["hidden"][0]["id"], "gw/b");
        assert_eq!(post(&state, None, true).await.status(), 400);
        assert_eq!(post(&state, Some("nope"), false).await.status(), 404);
    }

    #[test]
    fn a_newer_block_survives_the_reset() {
        let health = crate::services::model_health::ModelHealth::default();
        let now = Instant::now();
        health.cool_profile(
            "gw",
            Duration::from_mins(5),
            "out of credits: a".into(),
            now,
        );
        let (until, reason) = health.profile_cooldown("gw", now).unwrap();
        health.cool_profile(
            "gw",
            Duration::from_mins(9),
            "out of credits: b".into(),
            now,
        );
        assert!(!health.clear_profile_if("gw", until, &reason));
        assert!(health.profile_cooled("gw", now));
    }

    #[tokio::test]
    async fn recheck_all_refreshes_without_reset() {
        let server = gateway(100.0, 1.0).await;
        let state = state(&format!("{}/v1", server.uri()), &[]);
        cool(&state, "gw", "out of credits: empty");
        let got = body_of(post(&state, None, false).await).await;
        assert_eq!(row(&got, "gw")["quotas"][0]["remaining"], json!(99.0));
        assert!(row(&got, "gw")["cooldown"].is_object());
    }

    #[tokio::test]
    async fn profile_recheck_keeps_empty_budgets_and_rate_limits() {
        for (spent, reason) in [
            (100.0, "out of credits: empty"),
            (1.0, "rate limited: retry"),
        ] {
            let server = gateway(100.0, spent).await;
            let state = state(&format!("{}/v1", server.uri()), &[]);
            cool(&state, "gw", reason);
            let got = body_of(post(&state, Some("gw"), false).await).await;
            assert!(row(&got, "gw")["cooldown"].is_object());
            assert!(row(&got, "gw")["error"].is_null());
        }
    }

    #[tokio::test]
    async fn a_profile_recheck_leaves_the_other_profiles_untouched() {
        let server = gateway(100.0, 1.0).await;
        let other = MockServer::start().await;
        let state = state(
            &format!("{}/v1", server.uri()),
            &[("LLM_HUB_PLAIN_BASE_URL", &format!("{}/v1", other.uri()))],
        );
        cool(&state, "gw", "out of credits: empty");
        cool(&state, "plain", "rate limited: keep");
        let got = body_of(post(&state, Some("gw"), false).await).await;
        assert!(row(&got, "gw")["cooldown"].is_null());
        assert!(other.received_requests().await.unwrap().is_empty());
        assert_eq!(row(&got, "plain")["hidden"][0]["id"], "plain/p");
        assert!(row(&got, "plain")["cooldown"].is_object());
        assert_eq!(row(&got, "gw")["available"], json!(["gw/a", "gw/b"]));
    }

    #[tokio::test]
    async fn a_failed_quota_read_is_reported_and_keeps_the_cooldown() {
        let ok = gateway(100.0, 1.0).await;
        let state = state(&format!("{}/v1", ok.uri()), &[]);
        let _ = post(&state, Some("gw"), false).await;
        ok.reset().await;
        cool(&state, "gw", "out of credits: empty");
        let got = body_of(post(&state, Some("gw"), true).await).await;
        assert!(row(&got, "gw")["cooldown"].is_object());
        assert!(
            row(&got, "gw")["error"]
                .as_str()
                .unwrap()
                .contains("failed")
        );
        let got = body_of(post(&state, Some("gw"), false).await).await;
        assert!(
            row(&got, "gw")["error"]
                .as_str()
                .unwrap()
                .contains("failed")
        );
    }

    #[tokio::test]
    async fn reset_on_a_profile_without_a_quota_source_is_refused_loudly() {
        let state = state("http://127.0.0.1:9/v1", &[]);
        cool(&state, "plain", "out of credits: empty");
        let got = body_of(post(&state, Some("plain"), true).await).await;
        assert!(row(&got, "plain")["cooldown"].is_object());
        assert!(
            row(&got, "plain")["error"]
                .as_str()
                .unwrap()
                .contains("no quota source")
        );
    }
}
