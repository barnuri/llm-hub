use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::sync::{LazyLock, Mutex};
use utoipa::IntoParams;
use utoipa::ToSchema;

use axum::Json;
use axum::extract::{Path as UrlPath, Query, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use serde::Deserialize;
use serde_json::{Value, json};

use crate::configs::{KeepWarmConfig, ProfileConfig, mask_key};
use crate::consts::{DEFAULT_INSIGHTS_MIN_REQUESTS, DEFAULT_INSIGHTS_RANGE, VERSION};
use crate::dependencies::state::AppState;
use crate::ext::ConfigKind;
use crate::routes::models::send_models_request;
use crate::schemas::alias_input::{AliasInput, AliasUpdateInput};
use crate::schemas::alias_record::AliasRecord;
use crate::schemas::api_key_input::ApiKeyInput;
use crate::schemas::api_key_record::ApiKeyRecord;
use crate::schemas::app_error::AppError;
use crate::schemas::copilot_prices_input::CopilotPricesInput;
use crate::schemas::error_body::ErrorBody;
use crate::schemas::errors_report::ErrorsReport;
use crate::schemas::fallbacks_input::FallbacksInput;
use crate::schemas::insights::agent_report::AgentReport;
use crate::schemas::insights::insights_report::InsightsReport;
use crate::schemas::insights::model_catalog_entry::ModelCatalogEntry;
use crate::schemas::insights::model_cost::ModelCost;
use crate::schemas::insights::pick_by::PickBy;
use crate::schemas::insights_analysis_input::InsightsAnalysisInput;
use crate::schemas::keep_warm_input::KeepWarmInput;
use crate::schemas::keep_warm_summary::{KeepWarmSummary, SKIPS_SINCE_START};
use crate::schemas::media_fallback_input::MediaFallbackInput;
use crate::schemas::model_id::ModelId;
use crate::schemas::profile_input::ProfileInput;
use crate::schemas::usage_report::UsageReport;
use crate::services::aliases;
use crate::services::env_writer;
use crate::services::error_class::{ErrorClass, classify};
use crate::services::error_signature::{error_signature, group_errors};
use crate::services::extension_phases;
use crate::services::insights;
use crate::services::insights_analysis;
use crate::services::local_serving::pool::LocalModelState;
use crate::services::local_serving::registry_rows;
use crate::services::pricing::PricingBook;
use crate::services::session_insights;
use crate::services::stats::RequestOutcome;
use crate::services::store::{StatsFilter, Store, TierRoleRow, hash_key, now_ms};
use crate::utils::hex::to_hex;
use crate::utils::time::elapsed_ms;

#[derive(Debug, Deserialize, utoipa::ToSchema)]
pub struct ProviderInput {
    pub provider: String,
    pub api_key: String,
    pub name: Option<String>,
    /// Account id for a preset whose base URL needs one (Cloudflare Workers AI).
    #[serde(default)]
    pub account_id: Option<String>,
}

/// Liveness probe. Needs no key.
#[utoipa::path(get, path = "/healthz", tag = "system", summary = "Liveness", security(()),
    responses((status = 200, description = "The text `ok`", body = String)))]
pub async fn healthz() -> &'static str {
    "ok"
}

/// Readiness probe. Needs no key. Returns 503 until the first model refresh finishes.
#[utoipa::path(get, path = "/readyz", tag = "system", summary = "Readiness", security(()),
    responses((status = 200, description = "The hub finished startup", body = String), (status = 503, description = "The hub is still starting", body = String)))]
pub async fn readyz(State(state): State<AppState>) -> (StatusCode, &'static str) {
    if state.first_refresh().initialized() {
        (StatusCode::OK, "ok")
    } else {
        (StatusCode::SERVICE_UNAVAILABLE, "starting")
    }
}

/// Which build is running. Needs no key, like `/healthz`.
#[utoipa::path(get, path = "/api/build", tag = "system", summary = "Running build", security(()),
    responses((status = 200, description = "`git_sha`, `built_at` and `version` of the running binary", body = Object)))]
pub async fn build_info() -> Json<Value> {
    Json(build_info_value(
        crate::consts::GIT_SHA,
        crate::consts::BUILT_AT_MS,
        VERSION,
    ))
}

fn build_info_value(git_sha: &str, built_at_ms: &str, version: &str) -> Value {
    let built_at = built_at_ms
        .parse::<u64>()
        .ok()
        .filter(|ms| *ms > 0)
        .map(crate::utils::time::utc_iso8601);
    json!({"git_sha": git_sha, "built_at": built_at, "version": version})
}

#[utoipa::path(get, path = "/api/profiles", tag = "profiles", summary = "List profiles", responses((status = 200, description = "Profiles with managed and running flags, API keys masked", body = Object), (status = 401, description = "Missing or invalid hub key.", body = ErrorBody)))]
pub async fn list_profiles(State(state): State<AppState>) -> Json<Value> {
    let config = state.config();
    let health = state.upstream_health();
    let profiles: Vec<Value> = config
        .profiles
        .iter()
        .map(|p| {
            json!({
                "name": p.name,
                "display_name": p.display_name,
                "label": p.label(),
                "base_url": p.base_url,
                "api_key_masked": mask_key(&p.api_key),
                "headers": p.extra_headers.iter().cloned().collect::<HashMap<_, _>>(),
                "timeout_ms": p.timeout_ms,
                "enabled": p.enabled,
                "keep_warm": p.keep_warm,
                "models": p.static_models,
                "exclude_models": p.exclude_models,
                "healthy": health.get(&p.name).copied(),
                "idle": state.is_upstream_idle(&p.name),
                "managed": p.managed.is_some(),
                "copilot": p.copilot.is_some(),
                "peer": p.peer.as_ref().is_some_and(|peer| peer.enabled),
                "peer_allow_lan": p.peer.as_ref().is_some_and(|peer| peer.allow_lan),
                "peer_smart_auto": p.peer.as_ref().is_some_and(|peer| peer.smart_auto),
                "running": state.managed().is_running(&p.name)
                    || !running_local_models(&state, &p.name).is_empty(),
            })
        })
        .collect();
    Json(json!({
        "profiles": profiles,
        "default_fallbacks": config.default_fallbacks,
        "readonly": config.config_readonly,
        "copilot_prices_refresh_secs": config.copilot_prices_refresh.map_or(0, |d| d.as_secs()),
        "keep_warm": {
            "enabled": config.keep_warm.enabled,
            "idle_cap_minutes": config.keep_warm.idle_cap.as_secs() / 60,
            "overridden_by_env": keep_warm_pinned_by(|key| std::env::var_os(key).is_some()),
        },
        "media_fallback": {
            "enabled": config.media_fallback.enabled,
            "skip": config.media_fallback.skip,
            "vision_model": config.media_fallback.vision_model.as_ref().map(ModelId::qualified),
            "stt_model": config.media_fallback.stt_model.as_ref().map(ModelId::qualified),
            "overridden_by_env": media_fallback_pinned_by(|key| std::env::var_os(key).is_some()),
        },
        "persistent": config.persistent,
        "auth_enabled": config.master_key.is_some() || !state.api_key_hashes().is_empty(),
        "version": VERSION,
    }))
}

#[derive(Debug, Deserialize, ToSchema)]
pub struct SetLocalEngineInput {
    /// The engine name: `llama` or `mistralrs`.
    pub engine: String,
}

static ACTIVE_GATE_RUNS: LazyLock<Mutex<HashSet<String>>> =
    LazyLock::new(|| Mutex::new(HashSet::new()));

pub(crate) struct ActiveGateRun(String);

impl ActiveGateRun {
    pub(crate) fn acquire(key: String) -> Result<Self, AppError> {
        let mut active = ACTIVE_GATE_RUNS
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if !active.insert(key.clone()) {
            return Err(AppError::Conflict(
                "a gate is already running for this model".to_owned(),
            ));
        }
        Ok(Self(key))
    }
}

impl Drop for ActiveGateRun {
    fn drop(&mut self) {
        ACTIVE_GATE_RUNS
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .remove(&self.0);
    }
}

#[derive(Debug, Deserialize, Default, ToSchema)]
pub struct RunLocalGateInput {
    /// The engine to test. The registry engine is used when omitted.
    pub engine: Option<String>,
}

#[utoipa::path(post, path = "/api/local/models/{profile}/{model}/gate", tag = "models", summary = "Run a local model gate", params(("profile" = String, Path, description = "Local profile name"), ("model" = String, Path, description = "Registry model id")), request_body(content = RunLocalGateInput, description = "Optional engine selection", content_type = "application/json"), responses((status = 202, description = "The gate started", body = Object), (status = 400, description = "Invalid engine or model file.", body = ErrorBody), (status = 404, description = "Unknown local profile or model.", body = ErrorBody), (status = 409, description = "The model is running or already being gated.", body = ErrorBody), (status = 401, description = "Missing or invalid hub key.", body = ErrorBody)))]
pub async fn run_local_model_gate(
    State(state): State<AppState>,
    UrlPath((profile, model)): UrlPath<(String, String)>,
    Json(input): Json<RunLocalGateInput>,
) -> Result<(StatusCode, Json<Value>), AppError> {
    let config = state.config();
    let profile_config = config
        .profile(&profile)
        .ok_or_else(|| AppError::NotFound(format!("unknown profile {profile:?}")))?;
    let local = profile_config
        .local
        .as_ref()
        .ok_or_else(|| AppError::NotFound(format!("profile {profile:?} is not local")))?;
    let rows = state
        .local_pool()
        .rows(&profile)
        .ok_or_else(|| AppError::NotFound(format!("profile {profile:?} is not local")))?;
    let row = rows
        .iter()
        .find(|row| row.id == model)
        .ok_or_else(|| AppError::NotFound(format!("unknown model {profile}/{model}")))?;
    let engine = input
        .engine
        .as_deref()
        .map(registry_rows::Engine::from_name)
        .transpose()
        .map_err(AppError::BadRequest)?
        .unwrap_or(row.engine);
    registry_rows::resolve_model_file(row, &local.models_dir, &local.hf_cache)
        .map_err(AppError::BadRequest)?;
    let gate_guard = ActiveGateRun::acquire(format!("{profile}/{model}"))?;
    let local = local.clone();
    let task_state = state.clone();
    let task_profile = profile.clone();
    let task_model = model.clone();
    tokio::spawn(async move {
        let _guard = gate_guard;
        crate::services::local_tuner::gate::run::run(
            task_state.local_pool(),
            &task_profile,
            &task_model,
            engine,
            &local,
        )
        .await;
    });
    Ok((
        StatusCode::ACCEPTED,
        Json(json!({
            "ok": true,
            "profile": profile,
            "model": model,
            "engine": engine.as_str()
        })),
    ))
}

#[utoipa::path(get, path = "/api/local/gate", tag = "models", summary = "Latest local gate verdicts", responses((status = 200, description = "Latest gate records by profile, model and engine", body = Object), (status = 401, description = "Missing or invalid hub key.", body = ErrorBody)))]
pub async fn list_local_gate_verdicts(State(state): State<AppState>) -> Json<Value> {
    Json(json!({ "records": state.local_tuner().gate_records().as_ref() }))
}

#[utoipa::path(put, path = "/api/local/models/{profile}/{model}/engine", tag = "models", summary = "Set a local model engine", params(("profile" = String, Path, description = "Local profile name"), ("model" = String, Path, description = "Registry model id")), request_body(content = SetLocalEngineInput, description = "Engine selection", content_type = "application/json"), responses((status = 200, description = "The new engine", body = Object), (status = 400, description = "Invalid engine or mistralrs gate.", body = ErrorBody), (status = 404, description = "Unknown local profile or model.", body = ErrorBody), (status = 500, description = "Registry write failed.", body = ErrorBody), (status = 401, description = "Missing or invalid hub key.", body = ErrorBody)))]
pub async fn set_local_model_engine(
    State(state): State<AppState>,
    UrlPath((profile, model)): UrlPath<(String, String)>,
    Json(input): Json<SetLocalEngineInput>,
) -> Result<Json<Value>, AppError> {
    let engine = registry_rows::Engine::from_name(&input.engine).map_err(AppError::BadRequest)?;
    let config = state.config();
    let profile_config = config
        .profile(&profile)
        .ok_or_else(|| AppError::NotFound(format!("unknown profile {profile:?}")))?;
    let local = profile_config
        .local
        .as_ref()
        .ok_or_else(|| AppError::NotFound(format!("profile {profile:?} is not local")))?;
    let rows = registry_rows::read(&local.registry)
        .map_err(|err| AppError::Internal(format!("cannot read local model registry: {err}")))?;
    let row = rows
        .iter()
        .find(|row| row.id == model)
        .ok_or_else(|| AppError::NotFound(format!("unknown model {profile}/{model}")))?;
    if engine == registry_rows::Engine::Mistralrs {
        let model_path = registry_rows::resolve_model_file(row, &local.models_dir, &local.hf_cache)
            .map_err(AppError::BadRequest)?;
        crate::services::local_serving::gate_file::check_gate(local, &model, &model_path)
            .map_err(AppError::BadRequest)?;
    }
    registry_rows::set_engine(&local.registry, &model, engine).map_err(AppError::Internal)?;
    state.local_pool().restart(&profile, &model).await;
    state.local_pool().reload_now();
    state.clear_model_cache();
    Ok(Json(json!({
        "ok": true,
        "profile": profile,
        "model": model,
        "engine": engine.as_str()
    })))
}

#[utoipa::path(post, path = "/api/profiles", tag = "profiles", summary = "Create or update a profile", request_body(content = ProfileInput, description = "Profile fields. An omitted or empty api_key keeps the stored key.", content_type = "application/json"), responses((status = 200, description = "The saved profile", body = Object), (status = 400, description = "Invalid request.", body = ErrorBody), (status = 403, description = "Config is read-only (LLM_HUB_CONFIG_READONLY=true).", body = ErrorBody), (status = 500, description = "Internal error.", body = ErrorBody), (status = 401, description = "Missing or invalid hub key.", body = ErrorBody)))]
pub async fn upsert_profile(
    State(state): State<AppState>,
    Json(input): Json<ProfileInput>,
) -> Result<Json<Value>, AppError> {
    let env_file = state
        .runtime()
        .writable_env_file()
        .map_err(|_| AppError::ReadOnly)?;
    upsert_profile_in(&state, input, env_file, reload_config)
}

fn upsert_profile_in(
    state: &AppState,
    input: ProfileInput,
    env_file: &Path,
    reload: impl Fn(&AppState) -> Result<(), AppError>,
) -> Result<Json<Value>, AppError> {
    let name = input.name.trim().to_owned();
    extension_phases::changing(state, ConfigKind::ProfileSaved, Some(&name), || {
        upsert_profile_apply(state, input, env_file, reload)
    })
}

fn upsert_profile_apply(
    state: &AppState,
    input: ProfileInput,
    env_file: &Path,
    reload: impl Fn(&AppState) -> Result<(), AppError>,
) -> Result<Json<Value>, AppError> {
    upsert_profile_apply_with_metadata(state, input, None, env_file, reload)
}

fn peer_profile_settings(
    input: &ProfileInput,
    existing: Option<&ProfileConfig>,
) -> Option<crate::configs::PeerConfig> {
    match input.peer {
        None => existing.and_then(|profile| profile.peer.clone()),
        Some(false) => None,
        Some(true) => Some(crate::configs::PeerConfig {
            enabled: true,
            allow_lan: input.peer_allow_lan.unwrap_or(false),
            smart_auto: input.peer_smart_auto.unwrap_or(false),
        }),
    }
}

fn upsert_profile_apply_with_metadata(
    state: &AppState,
    input: ProfileInput,
    metadata: Option<&crate::services::provider_presets::ProviderPreset>,
    env_file: &Path,
    reload: impl Fn(&AppState) -> Result<(), AppError>,
) -> Result<Json<Value>, AppError> {
    let config = state.config();
    if config.config_readonly {
        return Err(AppError::ReadOnly);
    }
    let name = input.name.trim().to_string();
    if name.contains('/') || name.is_empty() {
        return Err(AppError::BadRequest(
            "profile name must be non-empty and contain no '/'".into(),
        ));
    }

    let existing = config.profile(&name);
    let peer = peer_profile_settings(&input, existing);
    let uses_copilot_auth = existing.is_some_and(|p| p.copilot.is_some());
    if uses_copilot_auth && input.api_key.as_deref().is_some_and(|k| !k.is_empty()) {
        return Err(AppError::BadRequest(format!(
            "profile {name} uses LLM_HUB_{}_AUTH, so it takes no API key",
            crate::configs::env_name(&name)
        )));
    }
    let api_key = match input.api_key.filter(|k| !k.is_empty()) {
        Some(key) => key,
        None => existing.map(|p| p.api_key.clone()).unwrap_or_default(),
    };
    let display_name = input
        .display_name
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());
    let base_url = if let Some(peer) = &peer {
        let origin = crate::configs::PeerConfig::normalize_url(&input.base_url, peer.allow_lan)
            .map_err(AppError::BadRequest)?;
        crate::configs::PeerConfig::api_base_url(&origin)
    } else {
        input.base_url.trim().trim_end_matches('/').to_string()
    };
    let profile = ProfileConfig {
        name,
        display_name,
        base_url,
        api_key,
        extra_headers: input.headers.unwrap_or_default().into_iter().collect(),
        timeout_ms: input.timeout_ms,
        enabled: input.enabled.unwrap_or(true),
        static_models: input.models.unwrap_or_default(),
        pricing: existing.map(|p| p.pricing).unwrap_or_default(),
        model_prices: existing.map(|p| p.model_prices.clone()).unwrap_or_default(),
        managed: existing.and_then(|p| p.managed.clone()),
        copilot: existing.and_then(|p| p.copilot.clone()),
        keep_warm: input
            .keep_warm
            .or_else(|| existing.map(|p| p.keep_warm))
            .unwrap_or(true),
        exclude_models: match input.exclude_models {
            Some(globs) => globs
                .into_iter()
                .map(|glob| glob.trim().to_string())
                .filter(|glob| !glob.is_empty())
                .collect(),
            None => existing
                .map(|p| p.exclude_models.clone())
                .unwrap_or_default(),
        },
        first_byte_timeout_ms: existing.and_then(|p| p.first_byte_timeout_ms),
        tuner: existing.map(|p| p.tuner.clone()).unwrap_or_default(),
        local: existing.and_then(|p| p.local.clone()),
        budget_monthly_usd: existing.and_then(|p| p.budget_monthly_usd),
        quota_cooldown: existing.and_then(|p| p.quota_cooldown),
        bedrock_chat_cache: existing.and_then(|p| p.bedrock_chat_cache),
        data_policy: metadata
            .map(|preset| preset.policy)
            .or_else(|| existing.map(|profile| profile.data_policy))
            .unwrap_or_default(),
        provider: metadata
            .map(|preset| preset.name.to_owned())
            .or_else(|| existing.and_then(|profile| profile.provider.clone())),
        known_quota_requests_per_day: metadata
            .and_then(|preset| preset.requests_per_day)
            .or_else(|| existing.and_then(|profile| profile.known_quota_requests_per_day)),
        extra_api_keys: existing.map_or_else(Vec::new, |profile| profile.extra_api_keys.clone()),
        peer,
    };
    if !profile.base_url.starts_with("http://") && !profile.base_url.starts_with("https://") {
        return Err(AppError::BadRequest(
            "base_url must start with http:// or https://".into(),
        ));
    }

    let mut names: Vec<String> = config.profiles.iter().map(|p| p.name.clone()).collect();
    if !names.contains(&profile.name) {
        names.push(profile.name.clone());
    }
    env_writer::upsert_profile(env_file, &profile, &names).map_err(AppError::Internal)?;
    reload(state)?;
    Ok(Json(json!({ "ok": true })))
}

#[utoipa::path(get, path = "/api/providers/health", tag = "providers", summary = "Provider health and quota", responses((status = 200, description = "Cached provider health and quota rows", body = Object), (status = 401, description = "Missing or invalid hub key.", body = ErrorBody)))]
pub async fn provider_health(State(state): State<AppState>) -> Json<Value> {
    Json(crate::services::provider_health::health(&state))
}

#[utoipa::path(post, path = "/api/providers", tag = "providers", summary = "Add a preset provider", request_body(content = ProviderInput, description = "Provider preset and API key", content_type = "application/json"), responses((status = 200, description = "The saved provider profile", body = Object), (status = 400, description = "Unknown provider or invalid input.", body = ErrorBody), (status = 403, description = "Config is read-only.", body = ErrorBody), (status = 401, description = "Missing or invalid hub key.", body = ErrorBody)))]
pub async fn add_provider(
    State(state): State<AppState>,
    Json(input): Json<ProviderInput>,
) -> Result<Json<Value>, AppError> {
    let env_file = state
        .runtime()
        .writable_env_file()
        .map_err(|_| AppError::ReadOnly)?;
    add_provider_in(&state, input, env_file, reload_config)
}

fn add_provider_in(
    state: &AppState,
    input: ProviderInput,
    env_file: &Path,
    reload: impl Fn(&AppState) -> Result<(), AppError>,
) -> Result<Json<Value>, AppError> {
    let preset = crate::services::provider_presets::find(&input.provider)
        .ok_or_else(|| AppError::BadRequest(format!("unknown provider: {}", input.provider)))?;
    if input.api_key.trim().is_empty() {
        return Err(AppError::BadRequest(
            "api_key is required: a free provider stays off until it has a key".into(),
        ));
    }
    let mut profile = preset.profile(input.api_key);
    if preset.needs_account_id() {
        let account = input
            .account_id
            .as_deref()
            .map(str::trim)
            .unwrap_or_default();
        if account.is_empty() || !account.chars().all(|c| c.is_ascii_alphanumeric()) {
            return Err(AppError::BadRequest(
                "account_id is required for this provider and must be alphanumeric".into(),
            ));
        }
        profile.base_url = profile.base_url.replace(
            crate::services::provider_presets::ACCOUNT_ID_PLACEHOLDER,
            account,
        );
    }
    if let Some(name) = input.name {
        name.trim().clone_into(&mut profile.name);
    }
    let name = profile.name.clone();
    let _saved = upsert_profile_apply_with_metadata(
        state,
        ProfileInput {
            name: name.clone(),
            display_name: profile.display_name,
            base_url: profile.base_url,
            api_key: Some(profile.api_key),
            headers: Some(profile.extra_headers.into_iter().collect()),
            timeout_ms: profile.timeout_ms,
            enabled: Some(profile.enabled),
            keep_warm: Some(profile.keep_warm),
            models: Some(profile.static_models),
            exclude_models: Some(profile.exclude_models),
            peer: None,
            peer_allow_lan: None,
            peer_smart_auto: None,
        },
        Some(preset),
        env_file,
        reload,
    )?;
    let config = state.config();
    let saved = config.profile(&name).ok_or_else(|| {
        AppError::Internal(format!("saved provider profile {name} was not loaded"))
    })?;
    Ok(Json(json!({
        "ok": true,
        "provider": preset.name,
        "profile": saved.name,
        "data_policy": saved.data_policy.as_str(),
    })))
}

#[utoipa::path(post, path = "/api/providers/{name}/test", tag = "providers", summary = "Test a provider upstream", params(("name" = String, Path, description = "Provider profile name")), responses((status = 200, description = "Test result with status and latency", body = Object), (status = 404, description = "Not found.", body = ErrorBody), (status = 401, description = "Missing or invalid hub key.", body = ErrorBody)))]
pub async fn test_provider(
    state: State<AppState>,
    name: UrlPath<String>,
) -> Result<Json<Value>, AppError> {
    test_profile(state, name).await
}

#[utoipa::path(post, path = "/api/fallbacks", tag = "profiles", summary = "Set the default fallback chain", request_body(content = FallbacksInput, description = "Ordered model ids", content_type = "application/json"), responses((status = 200, description = "Saved", body = Object), (status = 400, description = "Invalid request.", body = ErrorBody), (status = 403, description = "Config is read-only (LLM_HUB_CONFIG_READONLY=true).", body = ErrorBody), (status = 500, description = "Internal error.", body = ErrorBody), (status = 401, description = "Missing or invalid hub key.", body = ErrorBody)))]
pub async fn set_default_fallbacks(
    State(state): State<AppState>,
    Json(input): Json<FallbacksInput>,
) -> Result<Json<Value>, AppError> {
    let env_file = state
        .runtime()
        .writable_env_file()
        .map_err(|_| AppError::ReadOnly)?;
    set_default_fallbacks_in(&state, &input, env_file, reload_config)
}

fn set_default_fallbacks_in(
    state: &AppState,
    input: &FallbacksInput,
    env_file: &Path,
    reload: impl Fn(&AppState) -> Result<(), AppError>,
) -> Result<Json<Value>, AppError> {
    extension_phases::changing(state, ConfigKind::DefaultFallbacks, None, || {
        set_default_fallbacks_apply(state, input, env_file, reload)
    })
}

fn set_default_fallbacks_apply(
    state: &AppState,
    input: &FallbacksInput,
    env_file: &Path,
    reload: impl Fn(&AppState) -> Result<(), AppError>,
) -> Result<Json<Value>, AppError> {
    if state.config().config_readonly {
        return Err(AppError::ReadOnly);
    }
    let chain = crate::services::fallback::validate_chain(&input.fallbacks)
        .map_err(AppError::BadRequest)?;
    env_writer::set_default_fallbacks(env_file, &chain).map_err(AppError::Internal)?;
    reload(state)?;
    Ok(Json(json!({ "ok": true })))
}

#[utoipa::path(post, path = "/api/copilot/prices", tag = "copilot", summary = "Set the Copilot price refresh interval", request_body(content = CopilotPricesInput, description = "Refresh interval in seconds; 0 turns the fetch off", content_type = "application/json"), responses((status = 200, description = "Saved", body = Object), (status = 400, description = "Invalid request.", body = ErrorBody), (status = 403, description = "Config is read-only (LLM_HUB_CONFIG_READONLY=true).", body = ErrorBody), (status = 500, description = "Internal error.", body = ErrorBody), (status = 401, description = "Missing or invalid hub key.", body = ErrorBody)))]
pub async fn set_copilot_prices(
    State(state): State<AppState>,
    Json(input): Json<CopilotPricesInput>,
) -> Result<Json<Value>, AppError> {
    let env_file = state
        .runtime()
        .writable_env_file()
        .map_err(|_| AppError::ReadOnly)?;
    set_copilot_prices_in(&state, &input, env_file, reload_config)
}

fn set_copilot_prices_in(
    state: &AppState,
    input: &CopilotPricesInput,
    env_file: &Path,
    reload: impl Fn(&AppState) -> Result<(), AppError>,
) -> Result<Json<Value>, AppError> {
    extension_phases::changing(state, ConfigKind::CopilotPrices, None, || {
        set_copilot_prices_apply(state, input, env_file, reload)
    })
}

fn set_copilot_prices_apply(
    state: &AppState,
    input: &CopilotPricesInput,
    env_file: &Path,
    reload: impl Fn(&AppState) -> Result<(), AppError>,
) -> Result<Json<Value>, AppError> {
    if state.config().config_readonly {
        return Err(AppError::ReadOnly);
    }
    env_writer::set_copilot_prices_refresh(env_file, input.refresh_secs)
        .map_err(AppError::Internal)?;
    reload(state)?;
    state.copilot_prices().request_refresh();
    Ok(Json(json!({ "ok": true })))
}

#[utoipa::path(post, path = "/api/keep-warm", tag = "profiles", summary = "Configure keep-warm pings", request_body(content = KeepWarmInput, description = "Keep-warm switch and idle cap", content_type = "application/json"), responses((status = 200, description = "Saved summary", body = Object), (status = 400, description = "Invalid request.", body = ErrorBody), (status = 403, description = "Config is read-only (LLM_HUB_CONFIG_READONLY=true).", body = ErrorBody), (status = 500, description = "Internal error.", body = ErrorBody), (status = 401, description = "Missing or invalid hub key.", body = ErrorBody)))]
pub async fn set_keep_warm(
    State(state): State<AppState>,
    Json(input): Json<KeepWarmInput>,
) -> Result<Json<Value>, AppError> {
    let env_file = state
        .runtime()
        .writable_env_file()
        .map_err(|_| AppError::ReadOnly)?;
    set_keep_warm_in(&state, &input, env_file, reload_config)
}

fn set_keep_warm_in(
    state: &AppState,
    input: &KeepWarmInput,
    env_file: &Path,
    reload: impl Fn(&AppState) -> Result<(), AppError>,
) -> Result<Json<Value>, AppError> {
    extension_phases::changing(state, ConfigKind::KeepWarm, None, || {
        set_keep_warm_apply(state, input, env_file, reload)
    })
}

fn set_keep_warm_apply(
    state: &AppState,
    input: &KeepWarmInput,
    env_file: &Path,
    reload: impl Fn(&AppState) -> Result<(), AppError>,
) -> Result<Json<Value>, AppError> {
    if state.config().config_readonly {
        return Err(AppError::ReadOnly);
    }
    KeepWarmConfig::check_idle_cap_minutes(input.idle_cap_minutes).map_err(AppError::BadRequest)?;
    env_writer::set_keep_warm(env_file, input.enabled, input.idle_cap_minutes)
        .map_err(AppError::Internal)?;
    reload(state)?;
    Ok(Json(json!({ "ok": true })))
}

/// The stream to stop.
#[derive(Debug, Deserialize, IntoParams)]
#[into_params(parameter_in = Query)]
pub struct KillKeepWarmQuery {
    /// Worker key of the stream.
    pub worker: String,
    /// Stream key of the stream.
    pub stream: String,
}

#[utoipa::path(get, path = "/api/keep-warm/streams", tag = "profiles", summary = "List keep-warm streams and recent pings", responses((status = 200, description = "Live streams and the recent pings", body = Object), (status = 401, description = "Missing or invalid hub key.", body = ErrorBody)))]
pub async fn keep_warm_streams(
    State(state): State<AppState>,
) -> Json<crate::services::keep_warm::KeepWarmSnapshot> {
    Json(state.keep_warm().snapshot(std::time::Instant::now()))
}

#[utoipa::path(post, path = "/api/keep-warm/kill", tag = "profiles", summary = "Stop pinging one stream", params(KillKeepWarmQuery), responses((status = 200, description = "Stream dropped", body = Object), (status = 401, description = "Missing or invalid hub key.", body = ErrorBody), (status = 404, description = "Not found.", body = ErrorBody)))]
pub async fn kill_keep_warm_stream(
    State(state): State<AppState>,
    Query(query): Query<KillKeepWarmQuery>,
) -> Result<Json<Value>, AppError> {
    if state.keep_warm().kill(&query.worker, &query.stream) {
        Ok(Json(json!({ "ok": true })))
    } else {
        Err(AppError::NotFound(format!(
            "no kept stream '{}' for session '{}'",
            query.stream, query.worker
        )))
    }
}

#[utoipa::path(post, path = "/api/media-fallback", tag = "profiles", summary = "Configure media fallback", request_body(content = MediaFallbackInput, description = "Media fallback switch and its models", content_type = "application/json"), responses((status = 200, description = "Saved", body = Object), (status = 400, description = "Invalid request.", body = ErrorBody), (status = 403, description = "Config is read-only (LLM_HUB_CONFIG_READONLY=true).", body = ErrorBody), (status = 500, description = "Internal error.", body = ErrorBody), (status = 401, description = "Missing or invalid hub key.", body = ErrorBody)))]
pub async fn set_media_fallback(
    State(state): State<AppState>,
    Json(input): Json<MediaFallbackInput>,
) -> Result<Json<Value>, AppError> {
    let env_file = state
        .runtime()
        .writable_env_file()
        .map_err(|_| AppError::ReadOnly)?;
    set_media_fallback_in(&state, &input, env_file, reload_config)
}

fn set_media_fallback_in(
    state: &AppState,
    input: &MediaFallbackInput,
    env_file: &Path,
    reload: impl Fn(&AppState) -> Result<(), AppError>,
) -> Result<Json<Value>, AppError> {
    extension_phases::changing(state, ConfigKind::MediaFallback, None, || {
        if state.config().config_readonly {
            return Err(AppError::ReadOnly);
        }
        let (vision, stt) = (input.vision_model.trim(), input.stt_model.trim());
        for model in [vision, stt] {
            if !model.is_empty() && ModelId::parse(model).is_none() {
                return Err(AppError::BadRequest(format!(
                    "model must be <profile>/<model>: {model}"
                )));
            }
        }
        env_writer::set_media_fallback(env_file, input.enabled, input.skip, vision, stt)
            .map_err(AppError::Internal)?;
        reload(state)?;
        Ok(Json(json!({ "ok": true })))
    })
}

/// True when the service environment sets a media fallback variable the UI saves.
fn media_fallback_pinned_by(is_set: impl Fn(&str) -> bool) -> bool {
    [
        "LLM_HUB_MEDIA_FALLBACK",
        "LLM_HUB_MEDIA_SKIP",
        "LLM_HUB_MEDIA_FALLBACK_VISION_MODEL",
        "LLM_HUB_MEDIA_FALLBACK_STT_MODEL",
    ]
    .into_iter()
    .any(is_set)
}

/// True when the service environment sets a keep-warm variable, which a saved `.env` value cannot override.
fn keep_warm_pinned_by(is_set: impl Fn(&str) -> bool) -> bool {
    is_set("LLM_HUB_KEEP_WARM") || is_set("LLM_HUB_KEEP_WARM_IDLE_CAP_MINUTES")
}

#[utoipa::path(delete, path = "/api/profiles/{name}", tag = "profiles", summary = "Delete a profile", params(("name" = String, Path, description = "Profile name")), responses((status = 200, description = "Deleted", body = Object), (status = 404, description = "Not found.", body = ErrorBody), (status = 403, description = "Config is read-only (LLM_HUB_CONFIG_READONLY=true).", body = ErrorBody), (status = 500, description = "Internal error.", body = ErrorBody), (status = 401, description = "Missing or invalid hub key.", body = ErrorBody)))]
pub async fn delete_profile(
    State(state): State<AppState>,
    UrlPath(name): UrlPath<String>,
) -> Result<Json<Value>, AppError> {
    let env_file = state
        .runtime()
        .writable_env_file()
        .map_err(|_| AppError::ReadOnly)?;
    delete_profile_in(&state, &name, env_file, reload_config)
}

fn delete_profile_in(
    state: &AppState,
    name: &str,
    env_file: &Path,
    reload: impl Fn(&AppState) -> Result<(), AppError>,
) -> Result<Json<Value>, AppError> {
    extension_phases::changing(state, ConfigKind::ProfileDeleted, Some(name), || {
        delete_profile_apply(state, name, env_file, reload)
    })
}

fn delete_profile_apply(
    state: &AppState,
    name: &str,
    env_file: &Path,
    reload: impl Fn(&AppState) -> Result<(), AppError>,
) -> Result<Json<Value>, AppError> {
    let config = state.config();
    if config.config_readonly {
        return Err(AppError::ReadOnly);
    }
    if config.profile(name).is_none() {
        return Err(AppError::NotFound(format!("no such profile: {name}")));
    }
    let remaining: Vec<String> = config
        .profiles
        .iter()
        .map(|p| p.name.clone())
        .filter(|n| n != name)
        .collect();
    env_writer::remove_profile(env_file, name, &remaining).map_err(AppError::Internal)?;
    reload(state)?;
    Ok(Json(json!({ "ok": true })))
}

#[utoipa::path(post, path = "/api/profiles/{name}/test", tag = "profiles", summary = "Test a profile upstream", params(("name" = String, Path, description = "Profile name")), responses((status = 200, description = "Test result with status and latency", body = Object), (status = 404, description = "Not found.", body = ErrorBody), (status = 401, description = "Missing or invalid hub key.", body = ErrorBody)))]
pub async fn test_profile(
    State(state): State<AppState>,
    UrlPath(name): UrlPath<String>,
) -> Result<Json<Value>, AppError> {
    let config = state.config();
    let profile = config
        .profile(&name)
        .ok_or_else(|| AppError::NotFound(format!("no such profile: {name}")))?;
    let client = state
        .client(&name)
        .ok_or_else(|| AppError::Internal("no client".into()))?;

    let started = std::time::Instant::now();
    if profile.peer.is_some() {
        let snapshot = crate::services::peer::probe(&client, profile).await;
        state.set_upstream_health(&name, snapshot.reachable, &snapshot.message);
        state.set_peer_snapshot(&name, snapshot.clone());
        return Ok(Json(json!({
            "ok": snapshot.reachable,
            "latency_ms": elapsed_ms(started),
            "models": snapshot.models,
            "message": snapshot.message,
            "smoke_status": snapshot.smoke_status,
            "smoke_message": snapshot.smoke_message,
        })));
    }
    if let Some(local) = &profile.local {
        return Ok(Json(probe_local_registry(
            &state,
            &name,
            &local.registry,
            started,
        )));
    }
    // A managed profile's server starts on demand; the probe must not run against a stopped one.
    if let Err(e) = state.managed().ensure_running(profile).await {
        state.set_upstream_health(&name, false, &format!("The server did not start: {e}"));
        return Ok(Json(json!({ "ok": false, "error": e })));
    }
    let probe = send_models_request(&state, &client, profile);
    match tokio::time::timeout(crate::consts::MODELS_FANOUT_TIMEOUT, probe).await {
        Ok(Ok(response)) => {
            // A server with no `/v1/models` (whisper-server) is up when the profile lists its models statically.
            let no_models_route = response.status() == reqwest::StatusCode::NOT_FOUND
                && !profile.static_models.is_empty();
            let healthy = response.status().is_success() || no_models_route;
            state.set_upstream_health(
                &name,
                healthy,
                &format!("The test probe answered {}.", response.status()),
            );
            Ok(Json(json!({
                "ok": healthy,
                "status": response.status().as_u16(),
                "latency_ms": elapsed_ms(started),
            })))
        }
        Ok(Err(e)) => {
            state.set_upstream_health(&name, false, &format!("The test probe failed: {e}"));
            Ok(Json(json!({ "ok": false, "error": e })))
        }
        Err(_) => {
            state.set_upstream_health(&name, false, "The test probe timed out.");
            Ok(Json(json!({ "ok": false, "error": "timeout" })))
        }
    }
}

/// Probes a `KIND=local` profile by reading its registry. It starts no model: the profile is
/// healthy when the registry reads, and the reply names the models that run now.
fn probe_local_registry(
    state: &AppState,
    name: &str,
    registry: &Path,
    started: std::time::Instant,
) -> Value {
    match registry_rows::read(registry) {
        Ok(rows) => {
            state.set_upstream_health(
                name,
                true,
                &format!("The local model registry lists {} models.", rows.len()),
            );
            json!({
                "ok": true,
                "models": rows.len(),
                "running": running_local_models(state, name),
                "latency_ms": elapsed_ms(started),
            })
        }
        Err(e) => {
            let error = format!("cannot read the local model registry: {e}");
            state.set_upstream_health(name, false, &format!("The test probe failed: {error}"));
            json!({ "ok": false, "error": error })
        }
    }
}

/// The ids of the models of local profile `profile` whose process runs now.
fn running_local_models(state: &AppState, profile: &str) -> Vec<String> {
    state
        .local_pool()
        .snapshot()
        .into_iter()
        .filter(|model| model.profile == profile && model.state == LocalModelState::Running)
        .map(|model| model.id)
        .collect()
}

#[derive(Debug, Deserialize, Default, IntoParams)]
#[into_params(parameter_in = Query)]
pub struct RestartQuery {
    /// Restart through the service manager even while inference requests are in flight. Those requests are cut.
    #[serde(default)]
    pub force: bool,
}

/// Starts a successor hub and stops this one once the successor serves. Refuses with 409 while
/// inference requests are in flight, so open chats are not cut. With `force=true` it runs the
/// service manager restart (`llm-hub service restart`) and cuts requests in flight.
#[utoipa::path(post, path = "/api/restart", tag = "system", summary = "Restart the hub", params(RestartQuery), responses((status = 200, description = "Restart requested", body = Object), (status = 409, description = "Inference requests are in flight; retry when idle or pass force=true.", body = Object), (status = 401, description = "Missing or invalid hub key.", body = ErrorBody)))]
pub async fn restart_server(
    State(state): State<AppState>,
    Query(query): Query<RestartQuery>,
) -> Response {
    let active = crate::services::restart::active_inference();
    if active > 0 && !query.force {
        let body = json!({ "ok": false, "restarting": false, "active_inference": active });
        return (StatusCode::CONFLICT, Json(body)).into_response();
    }
    if query.force {
        crate::services::restart::request_force_restart(state.restart_notify());
    } else {
        crate::services::restart::request_restart(state.restart_notify());
    }
    Json(json!({ "ok": true, "restarting": true, "active_inference": active })).into_response()
}

#[derive(Debug, Deserialize, Default, IntoParams)]
#[into_params(parameter_in = Query)]
pub struct StatsQuery {
    /// `live` (default), `1d`, `7d`, `30d`, or `all`.
    #[serde(default)]
    pub range: Option<String>,
    pub profile: Option<String>,
    pub model: Option<String>,
    /// Keeps requests whose route starts with this text, for example `smart-auto`.
    pub routed_by: Option<String>,
}

#[utoipa::path(get, path = "/api/stats", tag = "stats", summary = "Request statistics", params(StatsQuery), responses((status = 200, description = "Aggregated request stats", body = Object), (status = 400, description = "Invalid request.", body = ErrorBody), (status = 500, description = "Internal error.", body = ErrorBody), (status = 401, description = "Missing or invalid hub key.", body = ErrorBody)))]
pub async fn stats(
    State(state): State<AppState>,
    Query(query): Query<StatsQuery>,
) -> Result<Json<Value>, AppError> {
    let range = query.range.as_deref().unwrap_or("live");
    let persistent = state.store().is_some();
    let profile = query
        .profile
        .as_ref()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());
    let model = query
        .model
        .as_ref()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());

    let routed_by_prefix = query
        .routed_by
        .as_ref()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());

    let book = state.pricing_book();
    let (snapshot, by_tier_role): (_, Vec<TierRoleRow>) = if range == "live" || !persistent {
        let mut snap = state.stats().snapshot(
            if persistent && range != "live" {
                "live"
            } else {
                range
            },
            persistent,
        );
        // Live registry cannot apply store filters; narrow client-side keys when asked.
        if let Some(profile) = &profile {
            snap.profiles.retain(|row| row.key == *profile);
            snap.models
                .retain(|row| row.key.starts_with(&format!("{profile}/")) || row.key == *profile);
        }
        if let Some(model) = &model {
            snap.models.retain(|row| row.key == *model);
        }
        if range != "live" && !persistent {
            snap.range = "live".into();
            snap.filterable = false;
        }
        snap.overview.keep_warm = in_memory_keep_warm(&state, persistent);
        crate::services::pricing::apply_costs(&mut snap, &book);
        (snap, Vec::new())
    } else {
        let since_ms = since_for_range(range, now_ms())?;
        let store = state
            .store()
            .ok_or_else(|| AppError::Internal("the store is not open".to_owned()))?;
        let filter = StatsFilter {
            since_ms,
            profile,
            model,
            routed_by_prefix,
            range_label: range.to_string(),
        };
        let mut snapshot = store.stats(&filter, &book).map_err(AppError::Internal)?;
        let by_tier_role = store
            .by_tier_role(&filter, &book)
            .map_err(AppError::Internal)?;
        snapshot.overview.keep_warm = stored_keep_warm(state.clone(), since_ms, book).await?;
        (snapshot, by_tier_role)
    };

    let mut body = serde_json::to_value(snapshot)
        .map_err(|e| AppError::Internal(format!("serialize stats failed: {e}")))?;
    body["by_tier_role"] = json!(by_tier_role);
    Ok(Json(body))
}

/// Keep-warm figures since startup, from the in-memory counters.
fn in_memory_keep_warm(state: &AppState, persisted: bool) -> KeepWarmSummary {
    let (pings, cost_usd) = state.keep_warm().ping_totals();
    KeepWarmSummary {
        keepwarm_pings: pings,
        keepwarm_cost_usd: cost_usd,
        keepwarm_skips: state.keep_warm().skip_counts(),
        keepwarm_skips_scope: Some(SKIPS_SINCE_START),
        persisted,
        ..KeepWarmSummary::default()
    }
}

/// Keep-warm figures for a stored range, read on the blocking pool.
async fn stored_keep_warm(
    state: AppState,
    since_ms: Option<u64>,
    book: PricingBook,
) -> Result<KeepWarmSummary, AppError> {
    tokio::task::spawn_blocking(move || {
        let store = state.store().ok_or("persistence is off")?;
        let mut summary = session_insights::keep_warm_summary(store, since_ms, &book)?;
        summary.keepwarm_skips = state.keep_warm().skip_counts();
        summary.keepwarm_skips_scope = Some(SKIPS_SINCE_START);
        Ok(summary)
    })
    .await
    .map_err(|e| AppError::Internal(format!("keep-warm read task failed: {e}")))?
    .map_err(AppError::Internal)
}

/// Lower bound in epoch milliseconds for a range label (`today`, `1d`, `7d`, `30d`, `all`).
/// `all` has no lower bound.
pub(crate) fn since_for_range(range: &str, now_ms: u64) -> Result<Option<u64>, AppError> {
    match range {
        "today" => Ok(Some(local_midnight_ms(now_ms))),
        "1d" => Ok(Some(now_ms.saturating_sub(86_400_000))),
        "7d" => Ok(Some(now_ms.saturating_sub(7 * 86_400_000))),
        "30d" => Ok(Some(now_ms.saturating_sub(30 * 86_400_000))),
        "all" => Ok(None),
        other => Err(AppError::BadRequest(format!(
            "unknown range '{other}' (expected today, 1d, 7d, 30d, all)"
        ))),
    }
}

/// Epoch milliseconds of the most recent local midnight at or before `now`. Uses the local UTC
/// offset from `localtime_r`, so a day that starts in DST is measured from its first hour.
#[cfg(unix)]
fn local_midnight_ms(now_ms: u64) -> u64 {
    let secs = libc::time_t::try_from(now_ms / 1000).unwrap_or(libc::time_t::MAX);
    // SAFETY: `localtime_r` writes only into `tm`, which lives on this stack frame.
    let mut tm: libc::tm = unsafe { std::mem::zeroed() };
    // SAFETY: `secs` and `tm` are valid for the call, and `localtime_r` keeps no pointer to them.
    if unsafe { libc::localtime_r(&raw const secs, &raw mut tm) }.is_null() {
        return now_ms.saturating_sub(86_400_000);
    }
    let into_day = u64::try_from(tm.tm_hour).unwrap_or(0) * 3600
        + u64::try_from(tm.tm_min).unwrap_or(0) * 60
        + u64::try_from(tm.tm_sec).unwrap_or(0);
    (now_ms / 1000)
        .saturating_sub(into_day)
        .saturating_mul(1000)
}

/// Without a POSIX local clock, the day starts at UTC midnight.
#[cfg(not(unix))]
fn local_midnight_ms(now_ms: u64) -> u64 {
    (now_ms / 86_400_000) * 86_400_000
}

#[cfg(test)]
mod local_midnight_tests {
    use super::local_midnight_ms;

    #[test]
    fn midnight_is_not_after_now_and_within_a_day() {
        let now = 1_783_000_000_123_u64;
        let midnight = local_midnight_ms(now);
        assert!(midnight <= now, "{midnight} > {now}");
        assert!(
            now - midnight < 86_400_000 + 3_600_000,
            "{}",
            now - midnight
        );
        assert_eq!(midnight % 1000, 0);
    }
}

#[utoipa::path(get, operation_id = "usage_history_all", path = "/api/usage", tag = "stats", summary = "Usage history with costs", responses((status = 200, description = "Usage and cost history. Needs persistence.", body = Object), (status = 500, description = "Internal error.", body = ErrorBody), (status = 401, description = "Missing or invalid hub key.", body = ErrorBody)))]
pub async fn usage(State(state): State<AppState>) -> Result<Json<Value>, AppError> {
    let Some(store) = state.store() else {
        return Err(AppError::BadRequest(
            "persistence is off — set LLM_HUB_PERSISTENT=true to keep usage history".into(),
        ));
    };
    let mut report = store.usage().map_err(AppError::Internal)?;
    let book = state.pricing_book();
    crate::services::pricing::apply_usage_costs(&mut report, &book);
    let recent = std::mem::take(&mut report.recent);
    let mut body = serde_json::to_value(report)
        .map_err(|e| AppError::Internal(format!("serialize usage report failed: {e}")))?;
    body["recent"] = json!(recent.iter().map(|row| row.reported()).collect::<Vec<_>>());
    Ok(Json(body))
}

#[derive(Debug, Deserialize, Default, IntoParams)]
#[into_params(parameter_in = Query)]
pub struct ErrorsQuery {
    /// `1d`, `7d` (default), `30d`, or `all`.
    #[serde(default)]
    pub range: Option<String>,
    /// Filter detail before truncation. Totals always cover the full window.
    pub category: Option<String>,
}

fn report_classes(category: Option<&str>) -> Result<&'static [ErrorClass], AppError> {
    use ErrorClass::{
        Budget, Entitlement, InvalidModel, Quota, Real, Recovered, Unavailable, Unsupported,
    };
    match category {
        None => Ok(&[]),
        Some("errors") => Ok(&[Real]),
        Some("recovered") => Ok(&[Recovered]),
        Some("warnings") => Ok(&[
            Quota,
            Entitlement,
            Budget,
            InvalidModel,
            Unavailable,
            Unsupported,
        ]),
        Some("unavailable") => Ok(&[Unavailable]),
        Some("unsupported") => Ok(&[Unsupported]),
        Some("quota") => Ok(&[Quota, Entitlement]),
        Some("budget") => Ok(&[Budget]),
        Some("invalid_model") => Ok(&[InvalidModel]),
        Some(_) => Err(AppError::BadRequest("Unknown error category".into())),
    }
}

/// Start of an errors window: `1d`, `7d`, `30d`, or `all` (no start).
fn errors_since_ms(range: &str) -> Result<Option<u64>, AppError> {
    match range {
        "1d" => Ok(Some(now_ms().saturating_sub(86_400_000))),
        "7d" => Ok(Some(now_ms().saturating_sub(7 * 86_400_000))),
        "30d" => Ok(Some(now_ms().saturating_sub(30 * 86_400_000))),
        "all" => Ok(None),
        other => Err(AppError::BadRequest(format!(
            "unknown errors range '{other}' (expected 1d, 7d, 30d, all)"
        ))),
    }
}

/// Most groups `/api/errors` returns.
const MAX_ERROR_GROUPS: usize = 100;

#[utoipa::path(get, path = "/api/errors", tag = "stats", summary = "Failed requests", params(ErrorsQuery), responses((status = 200, description = "Recent failed requests. Needs persistence.", body = Object), (status = 400, description = "Invalid request.", body = ErrorBody), (status = 500, description = "Internal error.", body = ErrorBody), (status = 401, description = "Missing or invalid hub key.", body = ErrorBody)))]
pub async fn errors(
    State(state): State<AppState>,
    Query(query): Query<ErrorsQuery>,
) -> Result<Json<Value>, AppError> {
    let Some(store) = state.store() else {
        return Err(AppError::BadRequest(
            "persistence is off — set LLM_HUB_PERSISTENT=true to keep usage history".into(),
        ));
    };
    let range = query.range.as_deref().unwrap_or("7d");
    let since_ms = errors_since_ms(range)?;
    let classes = report_classes(query.category.as_deref())?;
    let (total_errors, mut recent) = store
        .filtered_errors(since_ms, classes)
        .map_err(AppError::Internal)?;
    let mut tallies = store.error_tallies(since_ms).map_err(AppError::Internal)?;
    let mut priced = UsageReport {
        total_requests: total_errors,
        total_errors,
        total_tokens_in: 0,
        total_tokens_out: 0,
        recent: recent.iter().map(|entry| entry.row.clone()).collect(),
    };
    let book = state.pricing_book();
    crate::services::pricing::apply_usage_costs(&mut priced, &book);
    let counts = ClassCounts::from_tallies(&tallies);
    if !classes.is_empty() {
        tallies.retain(|row| classes.contains(&classify(row.error.as_deref(), row.status)));
    }
    for (entry, row) in recent.iter_mut().zip(priced.recent) {
        entry.row = row;
    }
    let body = serde_json::to_value(ErrorsReport {
        range: range.to_string(),
        total_errors,
        open_errors: counts.real_open,
        real_errors: counts.real,
        warning_errors: counts.quota
            + counts.entitlement
            + counts.invalid_model
            + counts.budget
            + counts.unavailable
            + counts.unsupported,
        unavailable_errors: counts.unavailable,
        unsupported_errors: counts.unsupported,
        budget_errors: counts.budget,
        invalid_model_errors: counts.invalid_model,
        quota_errors: counts.quota,
        recovered_errors: counts.recovered,
        entitlement_errors: counts.entitlement,
        recent,
        groups: group_errors(&tallies, MAX_ERROR_GROUPS),
    })
    .map_err(|e| AppError::Internal(format!("serialize errors report failed: {e}")))?;
    Ok(Json(body))
}

/// Failure counts of a window by class, from the grouped tallies.
#[derive(Debug, Default, PartialEq, Eq)]
struct ClassCounts {
    real: u64,
    quota: u64,
    invalid_model: u64,
    unavailable: u64,
    unsupported: u64,
    budget: u64,
    real_open: u64,
    recovered: u64,
    entitlement: u64,
}

impl ClassCounts {
    fn from_tallies(tallies: &[crate::services::error_signature::ErrorTally]) -> Self {
        let mut counts = Self::default();
        for tally in tallies {
            match classify(tally.error.as_deref(), tally.status) {
                ErrorClass::Real => {
                    counts.real += tally.count;
                    counts.real_open += tally.open;
                }
                ErrorClass::Quota => counts.quota += tally.count,
                ErrorClass::InvalidModel => counts.invalid_model += tally.count,
                ErrorClass::Unavailable => counts.unavailable += tally.count,
                ErrorClass::Unsupported => counts.unsupported += tally.count,
                ErrorClass::Budget => counts.budget += tally.count,
                ErrorClass::Recovered => counts.recovered += tally.count,
                ErrorClass::Entitlement => counts.entitlement += tally.count,
            }
        }
        counts
    }
}

#[derive(Debug, Deserialize, ToSchema)]
pub struct ResolveErrorsInput {
    /// Request ids from `/api/errors` `recent[].id`.
    pub ids: Vec<i64>,
    /// `true` marks the errors solved, `false` reopens them.
    pub solved: bool,
}

/// Marks failed requests solved (or reopens them). Solved errors stay in the DB for history.
#[utoipa::path(post, path = "/api/errors/resolve", tag = "stats", summary = "Mark errors solved or reopen them", request_body(content = ResolveErrorsInput, description = "Request ids and the solved flag", content_type = "application/json"), responses((status = 200, description = "Updated count", body = Object), (status = 400, description = "Invalid request.", body = ErrorBody), (status = 500, description = "Internal error.", body = ErrorBody), (status = 401, description = "Missing or invalid hub key.", body = ErrorBody)))]
pub async fn resolve_errors(
    State(state): State<AppState>,
    Json(input): Json<ResolveErrorsInput>,
) -> Result<Json<Value>, AppError> {
    let Some(store) = state.store() else {
        return Err(AppError::BadRequest(
            "persistence is off — set LLM_HUB_PERSISTENT=true to track solved errors".into(),
        ));
    };
    if input.ids.is_empty() {
        return Err(AppError::BadRequest("ids must not be empty".into()));
    }
    if input.ids.len() > MAX_RESOLVE_IDS {
        return Err(AppError::BadRequest(format!(
            "at most {MAX_RESOLVE_IDS} ids per request"
        )));
    }
    let resolved_ms = input.solved.then(now_ms);
    let updated = store
        .set_errors_resolved(&input.ids, resolved_ms)
        .map_err(AppError::Internal)?;
    Ok(Json(json!({ "updated": updated, "solved": input.solved })))
}

const MAX_RESOLVE_IDS: usize = 500;

#[derive(Debug, Deserialize, ToSchema)]
pub struct ResolveErrorGroupInput {
    /// Limit the action to the displayed class. Defaults to real errors.
    pub class: Option<ErrorClass>,
    /// `groups[].signature` from `/api/errors`.
    pub signature: String,
    /// Window the group came from: `1d`, `7d` (default), `30d`, or `all`.
    #[serde(default)]
    pub range: Option<String>,
    /// `true` (default) marks the group's open errors solved, `false` reopens its solved ones.
    #[serde(default = "default_true")]
    pub solved: bool,
}

fn default_true() -> bool {
    true
}

/// Marks every open failure whose signature matches solved (or reopens every solved one).
#[utoipa::path(post, path = "/api/errors/resolve-group", tag = "stats", summary = "Mark a whole error group solved or reopen it", request_body(content = ResolveErrorGroupInput, description = "Group signature, window and the solved flag", content_type = "application/json"), responses((status = 200, description = "Updated count", body = Object), (status = 400, description = "Invalid request.", body = ErrorBody), (status = 500, description = "Internal error.", body = ErrorBody), (status = 401, description = "Missing or invalid hub key.", body = ErrorBody)))]
pub async fn resolve_error_group(
    State(state): State<AppState>,
    Json(input): Json<ResolveErrorGroupInput>,
) -> Result<Json<Value>, AppError> {
    let Some(store) = state.store() else {
        return Err(AppError::BadRequest(
            "persistence is off — set LLM_HUB_PERSISTENT=true to track solved errors".into(),
        ));
    };
    if input.signature.trim().is_empty() {
        return Err(AppError::BadRequest("signature must not be empty".into()));
    }
    let since_ms = errors_since_ms(input.range.as_deref().unwrap_or("7d"))?;
    let target_class = input.class.unwrap_or(ErrorClass::Real);
    let ids: Vec<i64> = store
        .error_reasons(since_ms, !input.solved)
        .map_err(AppError::Internal)?
        .into_iter()
        .filter(|(_, error, status)| classify(error.as_deref(), *status) == target_class)
        .filter(|(_, error, status)| error_signature(error.as_deref(), *status) == input.signature)
        .map(|(id, _, _)| id)
        .collect();
    let resolved_ms = input.solved.then(now_ms);
    let updated = store
        .set_errors_resolved(&ids, resolved_ms)
        .map_err(AppError::Internal)?;
    Ok(Json(json!({ "updated": updated, "solved": input.solved })))
}

// --- hub api keys ---

#[utoipa::path(get, path = "/api/keys", tag = "keys", summary = "List hub API keys", responses((status = 200, description = "Keys without secrets", body = Object), (status = 500, description = "Internal error.", body = ErrorBody), (status = 401, description = "Missing or invalid hub key.", body = ErrorBody)))]
pub async fn list_api_keys(State(state): State<AppState>) -> Result<Json<Value>, AppError> {
    let Some(store) = state.store() else {
        return Ok(Json(json!({ "persistent": false, "keys": [] })));
    };
    let keys = store.list_api_keys().map_err(AppError::Internal)?;
    let rows: Vec<Value> = keys
        .iter()
        .map(|k| json!({ "name": k.name, "masked": k.masked, "enabled": k.enabled, "created_ms": k.created_ms }))
        .collect();
    Ok(Json(json!({ "persistent": true, "keys": rows })))
}

/// Creates a key and returns it ONCE — only the hash is stored.
#[utoipa::path(post, path = "/api/keys", tag = "keys", summary = "Create a hub API key", request_body(content = ApiKeyInput, description = "Key name", content_type = "application/json"), responses((status = 200, description = "The new key, shown once", body = Object), (status = 400, description = "Invalid request.", body = ErrorBody), (status = 403, description = "Config is read-only (LLM_HUB_CONFIG_READONLY=true).", body = ErrorBody), (status = 500, description = "Internal error.", body = ErrorBody), (status = 401, description = "Missing or invalid hub key.", body = ErrorBody)))]
pub async fn create_api_key(
    State(state): State<AppState>,
    Json(input): Json<ApiKeyInput>,
) -> Result<Json<Value>, AppError> {
    extension_phases::changing(
        &state,
        ConfigKind::ApiKeyCreated,
        Some(input.name.trim()),
        || create_api_key_apply(&state, &input),
    )
}

fn create_api_key_apply(state: &AppState, input: &ApiKeyInput) -> Result<Json<Value>, AppError> {
    let Some(store) = state.store() else {
        return Err(AppError::BadRequest(
            "persistence is off — set LLM_HUB_PERSISTENT=true to manage api keys".into(),
        ));
    };
    if input.name.trim().is_empty() {
        return Err(AppError::BadRequest("key name must not be empty".into()));
    }
    let key = generate_key();
    let record = ApiKeyRecord {
        name: input.name.trim().to_string(),
        key_hash: hash_key(&key),
        masked: mask_key(&key),
        enabled: true,
        created_ms: now_ms(),
    };
    store
        .insert_api_key(&record)
        .map_err(AppError::BadRequest)?;
    state.refresh_api_key_hashes();
    Ok(Json(json!({ "name": record.name, "key": key })))
}

#[utoipa::path(delete, path = "/api/keys/{name}", tag = "keys", summary = "Delete a hub API key", params(("name" = String, Path, description = "Key name")), responses((status = 200, description = "Deleted", body = Object), (status = 404, description = "Not found.", body = ErrorBody), (status = 403, description = "Config is read-only (LLM_HUB_CONFIG_READONLY=true).", body = ErrorBody), (status = 500, description = "Internal error.", body = ErrorBody), (status = 401, description = "Missing or invalid hub key.", body = ErrorBody)))]
pub async fn delete_api_key(
    State(state): State<AppState>,
    UrlPath(name): UrlPath<String>,
) -> Result<Json<Value>, AppError> {
    extension_phases::changing(&state, ConfigKind::ApiKeyDeleted, Some(&name), || {
        delete_api_key_apply(&state, &name)
    })
}

fn delete_api_key_apply(state: &AppState, name: &str) -> Result<Json<Value>, AppError> {
    let Some(store) = state.store() else {
        return Err(AppError::BadRequest("persistence is off".into()));
    };
    store.delete_api_key(name).map_err(AppError::Internal)?;
    state.refresh_api_key_hashes();
    Ok(Json(json!({ "ok": true })))
}

// --- model aliases ---

fn alias_persistence_error() -> AppError {
    AppError::BadRequest(
        "persistence is off — set LLM_HUB_PERSISTENT=true to manage model aliases".into(),
    )
}

fn alias_store(state: &AppState) -> Result<&Store, AppError> {
    state.store().ok_or_else(|| {
        tracing::warn!("model alias change refused: persistence is off");
        alias_persistence_error()
    })
}

fn alias_row(alias: &AliasRecord) -> Value {
    json!({
        "name": alias.name,
        "target": alias.target,
        "created_ms": alias.created_ms,
        "updated_ms": alias.updated_ms,
    })
}

async fn served_alias_targets(state: &AppState) -> HashSet<String> {
    let payload = crate::routes::models::enabled_models(state).await;
    aliases::served_ids(&payload)
}

fn alias_name_problem(name: &str) -> Option<AppError> {
    if aliases::valid_name(name) {
        return None;
    }
    tracing::warn!(
        alias = name,
        "model alias name rejected: use letters, digits, dot, underscore or dash"
    );
    Some(AppError::BadRequest(format!(
        "alias name \"{name}\" must be 1 to {} characters of [A-Za-z0-9._-]",
        aliases::NAME_MAX_BYTES
    )))
}

fn resolve_alias_target(
    name: &str,
    target: &str,
    aliases_by_name: &HashMap<String, String>,
    served: &HashSet<String>,
) -> Result<String, AppError> {
    let resolved = aliases::resolve_target(aliases_by_name, name, target).map_err(|message| {
        tracing::warn!(alias = name, requested = target, "{message}");
        AppError::BadRequest(message)
    })?;
    if !resolved.contains('/') || !served.contains(&resolved) {
        tracing::warn!(
            alias = name,
            requested = resolved.as_str(),
            "model alias target is not a model this hub serves"
        );
        return Err(AppError::BadRequest(format!(
            "alias \"{name}\" target \"{resolved}\" is not a model this hub serves; see GET /v1/models"
        )));
    }
    Ok(resolved)
}

#[utoipa::path(get, path = "/api/aliases", tag = "aliases", summary = "List model aliases", responses((status = 200, description = "Alias names, targets and timestamps.", body = Object), (status = 500, description = "Internal error.", body = ErrorBody), (status = 401, description = "Missing or invalid hub key.", body = ErrorBody)))]
pub async fn list_aliases(State(state): State<AppState>) -> Result<Json<Value>, AppError> {
    let Some(store) = state.store() else {
        return Ok(Json(json!({ "persistent": false, "aliases": [] })));
    };
    let aliases = store.list_aliases().map_err(AppError::Internal)?;
    let rows: Vec<Value> = aliases.iter().map(alias_row).collect();
    Ok(Json(json!({ "persistent": true, "aliases": rows })))
}

#[utoipa::path(post, path = "/api/aliases", tag = "aliases", summary = "Create a model alias", request_body(content = Object, description = "Alias name and the target model id", content_type = "application/json"), responses((status = 200, description = "The saved alias", body = Object), (status = 400, description = "Invalid name, unknown target, or persistence is off.", body = ErrorBody), (status = 409, description = "An alias with this name exists.", body = ErrorBody), (status = 500, description = "Internal error.", body = ErrorBody), (status = 401, description = "Missing or invalid hub key.", body = ErrorBody)))]
pub async fn create_alias(
    State(state): State<AppState>,
    Json(input): Json<AliasInput>,
) -> Result<Json<Value>, AppError> {
    alias_store(&state)?;
    let served = served_alias_targets(&state).await;
    extension_phases::changing(
        &state,
        ConfigKind::AliasSaved,
        Some(input.name.trim()),
        || create_alias_apply(&state, &input, &served),
    )
}

fn create_alias_apply(
    state: &AppState,
    input: &AliasInput,
    served: &HashSet<String>,
) -> Result<Json<Value>, AppError> {
    let store = alias_store(state)?;
    let name = input.name.trim();
    if let Some(problem) = alias_name_problem(name) {
        return Err(problem);
    }
    let existing = store.list_aliases().map_err(AppError::Internal)?;
    if existing.iter().any(|alias| alias.name == name) {
        tracing::warn!(
            alias = name,
            "model alias create refused: the name already exists"
        );
        return Err(AppError::Conflict(format!(
            "alias \"{name}\" already exists"
        )));
    }
    if served.contains(name) {
        tracing::warn!(
            alias = name,
            "model alias name rejected: it is also a served model id"
        );
        return Err(AppError::BadRequest(format!(
            "alias name \"{name}\" is also a served model id; choose another name"
        )));
    }
    let aliases_by_name: HashMap<String, String> = existing
        .iter()
        .map(|alias| (alias.name.clone(), alias.target.clone()))
        .collect();
    let target = resolve_alias_target(name, input.target.trim(), &aliases_by_name, served)?;
    let now = now_ms();
    let record = AliasRecord {
        name: name.to_owned(),
        target,
        created_ms: now,
        updated_ms: now,
    };
    store.insert_alias(&record).map_err(AppError::Internal)?;
    state.refresh_aliases();
    Ok(Json(alias_row(&record)))
}

#[utoipa::path(put, path = "/api/aliases/{name}", tag = "aliases", summary = "Update a model alias", params(("name" = String, Path, description = "Alias name")), request_body(content = Object, description = "New target model id", content_type = "application/json"), responses((status = 200, description = "The saved alias", body = Object), (status = 400, description = "Invalid name or unknown target.", body = ErrorBody), (status = 404, description = "Unknown alias.", body = ErrorBody), (status = 500, description = "Internal error.", body = ErrorBody), (status = 401, description = "Missing or invalid hub key.", body = ErrorBody)))]
pub async fn update_alias(
    State(state): State<AppState>,
    UrlPath(name): UrlPath<String>,
    Json(input): Json<AliasUpdateInput>,
) -> Result<Json<Value>, AppError> {
    alias_store(&state)?;
    let served = served_alias_targets(&state).await;
    let name = name.trim().to_owned();
    extension_phases::changing(&state, ConfigKind::AliasSaved, Some(&name), || {
        update_alias_apply(&state, &name, &input, &served)
    })
}

fn update_alias_apply(
    state: &AppState,
    name: &str,
    input: &AliasUpdateInput,
    served: &HashSet<String>,
) -> Result<Json<Value>, AppError> {
    let store = alias_store(state)?;
    if let Some(problem) = alias_name_problem(name) {
        return Err(problem);
    }
    let existing = store.list_aliases().map_err(AppError::Internal)?;
    let Some(current) = existing.iter().find(|alias| alias.name == name) else {
        tracing::warn!(
            alias = name,
            "model alias update refused: the name is unknown"
        );
        return Err(AppError::NotFound(format!("alias \"{name}\" not found")));
    };
    if served.contains(name) {
        tracing::warn!(
            alias = name,
            "model alias name rejected: it is also a served model id"
        );
        return Err(AppError::BadRequest(format!(
            "alias name \"{name}\" is also a served model id; choose another name"
        )));
    }
    let aliases_by_name: HashMap<String, String> = existing
        .iter()
        .map(|alias| (alias.name.clone(), alias.target.clone()))
        .collect();
    let target = resolve_alias_target(name, input.target.trim(), &aliases_by_name, served)?;
    let now = now_ms();
    if !store
        .update_alias(name, &target, now)
        .map_err(AppError::Internal)?
    {
        tracing::warn!(
            alias = name,
            "model alias update refused: the name is unknown"
        );
        return Err(AppError::NotFound(format!("alias \"{name}\" not found")));
    }
    state.refresh_aliases();
    Ok(Json(json!({
        "name": name,
        "target": target,
        "created_ms": current.created_ms,
        "updated_ms": now,
    })))
}

#[utoipa::path(delete, path = "/api/aliases/{name}", tag = "aliases", summary = "Delete a model alias", params(("name" = String, Path, description = "Alias name")), responses((status = 200, description = "Deleted", body = Object), (status = 400, description = "Persistence is off.", body = ErrorBody), (status = 404, description = "Unknown alias.", body = ErrorBody), (status = 500, description = "Internal error.", body = ErrorBody), (status = 401, description = "Missing or invalid hub key.", body = ErrorBody)))]
pub async fn delete_alias(
    State(state): State<AppState>,
    UrlPath(name): UrlPath<String>,
) -> Result<Json<Value>, AppError> {
    alias_store(&state)?;
    extension_phases::changing(&state, ConfigKind::AliasDeleted, Some(&name), || {
        delete_alias_apply(&state, &name)
    })
}

fn delete_alias_apply(state: &AppState, name: &str) -> Result<Json<Value>, AppError> {
    let store = alias_store(state)?;
    if !store.delete_alias(name).map_err(AppError::Internal)? {
        tracing::warn!(
            alias = name,
            "model alias delete refused: the name is unknown"
        );
        return Err(AppError::NotFound(format!("alias \"{name}\" not found")));
    }
    state.refresh_aliases();
    Ok(Json(json!({ "ok": true })))
}

fn generate_key() -> String {
    let bytes: [u8; 24] = rand::random();
    format!("sk-hub-{}", to_hex(&bytes))
}

pub(crate) fn reload_config(state: &AppState) -> Result<(), AppError> {
    crate::services::config_reload::reload(state)
        .map(|_| ())
        .map_err(AppError::Internal)
}

#[derive(Debug, Deserialize, Default, IntoParams)]
#[into_params(parameter_in = Query)]
pub struct InsightsQuery {
    /// `1d`, `7d` (default), `30d`, or `all`.
    #[serde(default)]
    pub range: Option<String>,
    pub profile: Option<String>,
    pub min_requests: Option<u64>,
    /// Criterion for `/api/insights/pick`; `overall` when omitted.
    pub by: Option<PickBy>,
}

/// Per-model speed, stability, health and category leaders.
#[utoipa::path(get, path = "/api/insights", tag = "insights", summary = "Per-model speed, stability and health", params(InsightsQuery), responses((status = 200, description = "Insights report", body = Object), (status = 500, description = "Internal error.", body = ErrorBody), (status = 401, description = "Missing or invalid hub key.", body = ErrorBody)))]
pub async fn insights(
    State(state): State<AppState>,
    Query(query): Query<InsightsQuery>,
) -> Result<Json<Value>, AppError> {
    let report = insights_report(&state, &query).await?;
    serde_json::to_value(report)
        .map(Json)
        .map_err(|e| AppError::Internal(format!("serialize insights failed: {e}")))
}

/// The best ranked model for `by`, so scripts can choose a model from stats.
#[utoipa::path(get, path = "/api/insights/pick", tag = "insights", summary = "Best model by a criterion", params(InsightsQuery), responses((status = 200, description = "The picked model", body = Object), (status = 500, description = "Internal error.", body = ErrorBody), (status = 401, description = "Missing or invalid hub key.", body = ErrorBody)))]
pub async fn insights_pick(
    State(state): State<AppState>,
    Query(query): Query<InsightsQuery>,
) -> Result<Json<Value>, AppError> {
    let report = insights_report(&state, &query).await?;
    let by = query.by.unwrap_or_default();
    let Some(picked) = insights::pick(&report, by) else {
        return Err(AppError::NotFound(format!(
            "no ranked model: none has {} or more calls in {} without a failure streak",
            report.min_requests, report.range
        )));
    };
    serde_json::to_value(picked)
        .map(Json)
        .map_err(|e| AppError::Internal(format!("serialize pick failed: {e}")))
}

/// Full insights for agents: plain-language summary, every pick, per-model
/// metrics and failure reasons in one JSON document.
#[utoipa::path(get, path = "/api/insights/report", tag = "insights", summary = "Insights as one document for agents", params(InsightsQuery), responses((status = 200, description = "Insights document", body = Object), (status = 500, description = "Internal error.", body = ErrorBody), (status = 401, description = "Missing or invalid hub key.", body = ErrorBody)))]
pub async fn insights_agent_report(
    State(state): State<AppState>,
    Query(query): Query<InsightsQuery>,
) -> Result<Json<Value>, AppError> {
    let report = agent_report(&state, &query).await?;
    serde_json::to_value(report)
        .map(Json)
        .map_err(|e| AppError::Internal(format!("serialize agent report failed: {e}")))
}

async fn agent_report(state: &AppState, query: &InsightsQuery) -> Result<AgentReport, AppError> {
    let window = insights_window(state, query).await?;
    Ok(insights::build_agent_report_priced(
        &window.outcomes,
        &window.catalog,
        &window.range,
        window.profile,
        window.min_requests,
        now_ms(),
        &window.evidence,
    ))
}

/// Models for a manual AI analysis of the insights, with the estimated cost of one run and
/// the recommended one: the highest quality whose run costs no more than the fair limit.
#[utoipa::path(get, path = "/api/insights/analysis/models", tag = "insights", summary = "Models for an AI analysis of the insights", params(InsightsQuery), responses((status = 200, description = "Candidates, recommended first", body = Object), (status = 400, description = "Invalid request.", body = ErrorBody), (status = 500, description = "Internal error.", body = ErrorBody), (status = 401, description = "Missing or invalid hub key.", body = ErrorBody)))]
pub async fn insights_analysis_models(
    State(state): State<AppState>,
    Query(query): Query<InsightsQuery>,
) -> Result<Json<Value>, AppError> {
    let report = agent_report(&state, &query).await?;
    let input_tokens =
        insights_analysis::estimate_input_tokens(&insights_analysis::compact_report(&report));
    let book = state.pricing_book();
    let candidates = insights_analysis::candidates(&report.models, |model| {
        book.estimate(
            model,
            input_tokens,
            insights_analysis::ANALYSIS_EXPECTED_OUTPUT_TOKENS,
            0,
            0,
        )
    });
    Ok(Json(json!({
        "estimated_input_tokens": input_tokens,
        "max_output_tokens": insights_analysis::ANALYSIS_MAX_OUTPUT_TOKENS,
        "expected_output_tokens": insights_analysis::ANALYSIS_EXPECTED_OUTPUT_TOKENS,
        "fair_run_usd": insights_analysis::FAIR_RUN_USD,
        "candidates": candidates,
    })))
}

/// Runs one AI analysis of the insights on the chosen model and returns its Markdown.
/// The hub calls the model once, with no fallbacks, and records the call and its cost.
#[utoipa::path(post, path = "/api/insights/analysis", tag = "insights", summary = "Run an AI analysis of the insights", params(InsightsQuery), request_body(content = InsightsAnalysisInput, description = "The model to run on", content_type = "application/json"), responses((status = 200, description = "Analysis Markdown and the run's cost", body = Object), (status = 400, description = "Invalid request.", body = ErrorBody), (status = 503, description = "The model call failed.", body = ErrorBody), (status = 500, description = "Internal error.", body = ErrorBody), (status = 401, description = "Missing or invalid hub key.", body = ErrorBody)))]
pub async fn insights_analyze(
    State(state): State<AppState>,
    Query(query): Query<InsightsQuery>,
    Json(input): Json<InsightsAnalysisInput>,
) -> Result<Json<Value>, AppError> {
    let model_id = crate::schemas::model_id::ModelId::parse(input.model.trim())
        .filter(|id| state.config().profile(&id.profile).is_some())
        .ok_or_else(|| {
            AppError::BadRequest(format!(
                "unknown model '{}': use <profile>/<model> from /v1/models",
                input.model
            ))
        })?;
    let report = agent_report(&state, &query).await?;
    let compact = insights_analysis::compact_report(&report);
    let body = insights_analysis::request_body(&model_id.model, &compact);
    let started = std::time::Instant::now();
    let reply = crate::routes::proxy::send_internal_chat(
        &state,
        &model_id,
        bytes::Bytes::from(body.to_string()),
        insights_analysis::ANALYSIS_CLIENT,
    )
    .await;
    let text = reply
        .ok
        .then(|| insights_analysis::reply_text(&reply.body))
        .flatten()
        .ok_or_else(|| {
            let detail = insights_analysis::empty_reply_reason(&reply.body)
                .filter(|_| reply.ok)
                .map_or_else(
                    || {
                        String::from_utf8_lossy(&reply.body)
                            .chars()
                            .take(300)
                            .collect()
                    },
                    str::to_string,
                );
            AppError::UpstreamUnavailable(format!(
                "{} failed the analysis: HTTP {}: {detail}",
                model_id.qualified(),
                reply.status,
            ))
        })?;
    Ok(Json(json!({
        "model": model_id.qualified(),
        "markdown": text,
        "cost_usd": reply.cost_usd,
        "latency_ms": elapsed_ms(started),
    })))
}

struct InsightsWindow {
    outcomes: Vec<RequestOutcome>,
    catalog: HashMap<String, ModelCatalogEntry>,
    evidence: insights::ModelEvidence,
    range: String,
    profile: Option<String>,
    min_requests: u64,
}

async fn insights_report(
    state: &AppState,
    query: &InsightsQuery,
) -> Result<InsightsReport, AppError> {
    let window = insights_window(state, query).await?;
    Ok(insights::build_report_priced(
        &window.outcomes,
        &window.catalog,
        &window.range,
        window.min_requests,
        now_ms(),
        &window.evidence,
    ))
}

async fn insights_window(
    state: &AppState,
    query: &InsightsQuery,
) -> Result<InsightsWindow, AppError> {
    let Some(store) = state.store() else {
        return Err(AppError::BadRequest(
            "persistence is off — set LLM_HUB_PERSISTENT=true to keep usage history".into(),
        ));
    };
    let range = query.range.as_deref().unwrap_or(DEFAULT_INSIGHTS_RANGE);
    let since_ms = match range {
        "1d" => Some(now_ms().saturating_sub(86_400_000)),
        "7d" => Some(now_ms().saturating_sub(7 * 86_400_000)),
        "30d" => Some(now_ms().saturating_sub(30 * 86_400_000)),
        "all" => None,
        other => {
            return Err(AppError::BadRequest(format!(
                "unknown insights range '{other}' (expected 1d, 7d, 30d, all)"
            )));
        }
    };
    let profile = query
        .profile
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    let mut outcomes = store
        .filtered_outcomes(&StatsFilter {
            since_ms,
            profile: profile.clone(),
            model: None,
            routed_by_prefix: None,
            range_label: range.to_string(),
        })
        .map_err(AppError::Internal)?;
    outcomes.extend(
        store
            .native_usage_outcomes(since_ms)
            .map_err(AppError::Internal)?
            .into_iter()
            .filter(|outcome| {
                profile
                    .as_deref()
                    .is_none_or(|wanted| outcome.profile == wanted)
            }),
    );
    outcomes.sort_by_key(|outcome| outcome.ts_ms);
    let catalog = insights_catalog(state, profile.as_deref()).await;
    let book = state.pricing_book();
    let native_costs = store
        .native_usage_costs(since_ms)
        .map_err(AppError::Internal)?;
    let native_sources = store
        .native_usage_sources(since_ms)
        .map_err(AppError::Internal)?;
    let costs = model_costs(&outcomes, &book, &native_costs, &native_sources);
    let verdicts = store
        .usage_verdicts(since_ms)
        .map_err(AppError::Internal)?
        .into_iter()
        .filter(|verdict| {
            profile
                .as_deref()
                .is_none_or(|wanted| verdict.model.split('/').next() == Some(wanted))
        })
        .collect();
    Ok(InsightsWindow {
        outcomes,
        catalog,
        evidence: insights::ModelEvidence { costs, verdicts },
        range: range.to_string(),
        profile,
        min_requests: query
            .min_requests
            .unwrap_or(DEFAULT_INSIGHTS_MIN_REQUESTS)
            .max(1),
    })
}

/// Spend and free flag per model over the window. Keep-warm pings cost nothing a user chose, so they are skipped.
fn model_costs(
    outcomes: &[RequestOutcome],
    book: &crate::services::pricing::PricingBook,
    native_costs: &HashMap<String, Option<f64>>,
    native_sources: &HashMap<String, Option<String>>,
) -> insights::ModelCosts {
    let mut costs = insights::ModelCosts::new();
    for outcome in outcomes.iter().filter(|outcome| {
        !crate::services::harness::is_keep_warm(outcome.client.as_deref())
            && !crate::services::error_class::is_hidden_failure(
                outcome.status,
                outcome.error.as_deref(),
            )
    }) {
        let entry = costs
            .entry(outcome.model_key.clone())
            .or_insert_with(|| ModelCost {
                usd: 0.0,
                free: book.is_local_model(&outcome.model_key),
                ..ModelCost::default()
            });
        if let Some(source) = outcome
            .traceparent
            .as_deref()
            .and_then(|trace_id| native_sources.get(trace_id))
        {
            match source.as_deref() {
                Some("provider") => entry.tokens_provider_calls += 1,
                Some("estimate") => entry.tokens_estimated_calls += 1,
                Some("absent") => entry.tokens_absent_calls += 1,
                _ => entry.tokens_legacy_unknown_calls += 1,
            }
        }
        match outcome
            .traceparent
            .as_deref()
            .and_then(|trace_id| native_costs.get(trace_id))
            .copied()
        {
            Some(Some(usd)) => {
                entry.usd += usd;
                entry.reported_calls += 1;
            }
            Some(None) => entry.unknown_calls += 1,
            None => {
                entry.usd += crate::services::pricing::outcome_cost_parts(book, outcome).total();
                entry.estimated_calls += 1;
            }
        }
    }
    costs
}

/// Enabled models from the hub's model list (cached, refreshed when cold),
/// narrowed to `profile` when one is given.
async fn insights_catalog(
    state: &AppState,
    profile: Option<&str>,
) -> HashMap<String, ModelCatalogEntry> {
    let payload = match state.model_cache() {
        Some(cached) => cached.payload.clone(),
        None => crate::routes::models::refresh_models(state).await,
    };
    let config = state.config();
    insights::catalog_from_models(&payload)
        .into_iter()
        .filter(|(id, _)| {
            let model_profile = id.split('/').next().unwrap_or_default();
            let enabled = config
                .profiles
                .iter()
                .any(|p| p.enabled && p.name == model_profile);
            enabled && profile.is_none_or(|wanted| wanted == model_profile)
        })
        .collect()
}

#[cfg(test)]
mod tests {
    #[test]
    fn open_errors_count_only_real_unsolved_failures() {
        use crate::services::error_signature::ErrorTally;
        let tally = |error: &str, count: u64, open: u64| ErrorTally {
            reset_ms: None,
            error: Some(error.to_owned()),
            status: 502,
            model: "m".into(),
            profile: "p".into(),
            count,
            open,
            first_ts_ms: 1,
            last_ts_ms: 2,
        };
        let counts = super::ClassCounts::from_tallies(&[
            tally("Rate limit reached", 5, 3),
            tally("invalid request", 9, 3),
            tally("Invalid model: x", 12, 10),
            tally("Budget exceeded", 8, 8),
            tally("HTTP 429; retried on the next fallback", 7, 7),
            tally("Insufficient balance or no resource package.", 4, 4),
        ]);
        assert_eq!(
            counts,
            super::ClassCounts {
                real: 9,
                quota: 5,
                invalid_model: 12,
                unavailable: 0,
                unsupported: 0,
                budget: 12,
                real_open: 3,
                recovered: 7,
                entitlement: 0
            }
        );
    }

    use std::collections::HashMap;
    use std::path::PathBuf;
    use std::sync::Arc;

    use tempfile::TempDir;
    use wiremock::matchers::{header, method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    use super::*;
    use crate::configs::{CopilotFlow, HubConfig};
    use crate::consts::COPILOT_INTEGRATION_ID;
    use crate::routes::models::MODELS_PATH;
    use crate::services::copilot_headers::HEADER_API_VERSION;
    use crate::services::credential_store::CredentialStore;
    use crate::services::data_policy::DataPolicy;
    use crate::services::fake_gh_cli::FakeGhCli;
    use crate::services::gh_cli::GhOutcome;
    use crate::services::memory_credential_store::MemoryCredentialStore;
    use crate::services::store::Store;

    const DEAD_BASE_URL: &str = "http://127.0.0.1:9";
    const LOGIN_TOKEN: &str = "gho_from_login";
    const FIRST_COPILOT_TOKEN: &str = "tid=first";
    const SECOND_COPILOT_TOKEN: &str = "tid=second";
    const EXCHANGE_PATH: &str = "/copilot_internal/v2/token";
    const STATIC_KEY: &str = "sk-static";

    fn state_for(vars: &[(&str, &str)]) -> AppState {
        state_with(vars, None)
    }

    fn state_with(vars: &[(&str, &str)], hub_store: Option<Store>) -> AppState {
        let vars: HashMap<String, String> = vars
            .iter()
            .map(|(key, value)| ((*key).to_string(), (*value).to_string()))
            .collect();
        let store = MemoryCredentialStore::default();
        store
            .set(
                &CopilotFlow::Vscode.credential_account("github.com"),
                LOGIN_TOKEN,
            )
            .unwrap();
        let gh = FakeGhCli::new(GhOutcome::Failed("gh not used".into()));
        AppState::with_seams(
            HubConfig::from_map(&vars).unwrap(),
            hub_store,
            Arc::new(store),
            Arc::new(gh),
        )
        .unwrap()
    }

    fn persistent_state(kind: &str, vars: &[(&str, &str)]) -> (TempDir, AppState) {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("hub.db");
        let db = db.to_str().unwrap();
        let mut all = vec![("LLM_HUB_PERSISTENT", "true"), ("LLM_HUB_STORE_PATH", db)];
        all.extend_from_slice(vars);
        let state = state_with(&all, Some(Store::open(kind, Some(db)).unwrap()));
        (dir, state)
    }

    fn env_file(dir: &TempDir, vars: &[(&str, &str)]) -> PathBuf {
        let path = dir.path().join(".env");
        let body: String = vars
            .iter()
            .map(|(key, value)| format!("{key}={value}"))
            .collect::<Vec<_>>()
            .join("\n");
        std::fs::write(&path, body).unwrap();
        path
    }

    fn reload_from(env_file: &Path) -> impl Fn(&AppState) -> Result<(), AppError> + '_ {
        move |state| {
            let vars: HashMap<String, String> = dotenvy::from_path_iter(env_file)
                .unwrap()
                .flatten()
                .collect();
            let config = HubConfig::from_map(&vars).map_err(AppError::Internal)?;
            state.swap_config(config).map_err(AppError::Internal)
        }
    }

    fn outcome(model_key: &str, status: u16) -> RequestOutcome {
        RequestOutcome {
            profile: model_key.split('/').next().unwrap().to_string(),
            model_key: model_key.to_string(),
            status,
            ts_ms: now_ms(),
            latency_ms: 1000,
            ttft_ms: Some(100),
            tokens_in: 1000,
            tokens_out: 100,
            cache_read_tokens: 0,
            cache_write_tokens: 0,
            uncached_input_tokens: None,
            error: (status >= 400).then(|| format!("{model_key} failed with {status}")),
            client: None,
            session_id: None,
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
    fn model_costs_price_calls_skip_keep_warm_and_mark_local_free() {
        let mut book = PricingBook::default();
        book.local_profiles.insert("llama".into());
        let cloud = crate::configs::TokenRates {
            input_per_1m: 1.0,
            ..Default::default()
        };
        book.listed = Arc::new(HashMap::from([(
            "cloud/a".to_string(),
            crate::configs::PriceCard::flat(cloud),
        )]));
        let mut warm = outcome("cloud/a", 200);
        warm.client = Some(crate::consts::KEEP_WARM_CLIENT.into());
        let outcomes = [
            outcome("cloud/a", 200),
            outcome("cloud/a", 200),
            warm,
            outcome("llama/b", 200),
        ];

        let costs = model_costs(&outcomes, &book, &HashMap::new(), &HashMap::new());

        assert!((costs["cloud/a"].usd - 0.002).abs() < 1e-9);
        assert!(!costs["cloud/a"].free);
        assert!(costs["llama/b"].free);
        assert!(costs["llama/b"].usd.abs() < f64::EPSILON);
    }

    #[test]
    fn model_costs_use_reported_native_cost() {
        let mut native = outcome("native/model", 200);
        native.traceparent = Some("4bf92f3577b34da6a3ce929d0e0e4736".into());
        let costs = model_costs(
            &[native],
            &PricingBook::default(),
            &HashMap::from([("4bf92f3577b34da6a3ce929d0e0e4736".to_owned(), Some(0.01))]),
            &HashMap::new(),
        );

        assert!((costs["native/model"].usd - 0.01).abs() < f64::EPSILON);
    }

    #[test]
    fn model_costs_separate_unknown_zero_and_estimate() {
        let mut unknown = outcome("native/u", 200);
        unknown.traceparent = Some("a".repeat(32));
        let mut zero = outcome("native/z", 200);
        zero.traceparent = Some("b".repeat(32));
        let native = HashMap::from([("a".repeat(32), None), ("b".repeat(32), Some(0.0))]);
        let costs = model_costs(
            &[unknown, zero, outcome("p/e", 200)],
            &PricingBook::default(),
            &native,
            &HashMap::new(),
        );
        assert_eq!(
            (
                costs["native/u"].unknown_calls,
                costs["native/u"].reported_calls
            ),
            (1, 0)
        );
        assert_eq!(
            (
                costs["native/z"].reported_calls,
                costs["native/z"].unknown_calls
            ),
            (1, 0)
        );
        assert_eq!(costs["p/e"].estimated_calls, 1);
    }

    #[test]
    fn mixed_token_sources_stay_separate_through_store_and_insights() {
        use crate::schemas::task_usage_report::TaskUsageReport;
        use crate::services::store::Store;
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open("sqlite", Some(dir.path().join("m.db").to_str().unwrap())).unwrap();
        let report = |c: &str, src: Option<&str>, tin: u64, tout: u64| TaskUsageReport {
            source: "native".into(),
            harness: None,
            provider: None,
            model: "acme/m".into(),
            tokens_in: tin,
            tokens_out: tout,
            cost_usd: None,
            duration_ms: 1,
            passed: true,
            outcome: "pass".into(),
            trace_id: Some(c.repeat(32)),
            data_policy: None,
            task_id: format!("t{c}"),
            usage_source: src.map(str::to_owned),
        };
        for (c, src, i, o) in [
            ("a", Some("provider"), 0, 0),
            ("b", Some("provider"), 100, 10),
            ("c", Some("estimate"), 50, 5),
            ("d", Some("absent"), 0, 0),
            ("e", None, 7, 3),
        ] {
            store.save_usage_report(&report(c, src, i, o), 10).unwrap();
        }
        let outcomes = store.native_usage_outcomes(None).unwrap();
        assert_eq!(outcomes.len(), 5);
        let sources = store.native_usage_sources(None).unwrap();
        let costs = model_costs(
            &outcomes,
            &PricingBook::default(),
            &store.native_usage_costs(None).unwrap(),
            &sources,
        );
        let c = &costs["acme/m"];
        assert_eq!(
            (
                c.tokens_provider_calls,
                c.tokens_estimated_calls,
                c.tokens_absent_calls,
                c.tokens_legacy_unknown_calls
            ),
            (2, 1, 1, 1)
        );
        assert_eq!(c.unknown_calls, 5);
        let report = insights::build_report_priced(
            &outcomes,
            &HashMap::new(),
            "all",
            1,
            0,
            &insights::ModelEvidence {
                costs,
                verdicts: Vec::new(),
            },
        );
        let m = report.models.iter().find(|m| m.model == "acme/m").unwrap();
        assert_eq!((m.requests, m.tokens_in, m.tokens_out), (5, 157, 18));
        assert_eq!(m.tokens_provider_calls, 2);
        assert_eq!(m.tokens_legacy_unknown_calls, 1);
    }

    fn record(state: &AppState, outcomes: &[RequestOutcome]) -> Vec<i64> {
        let store = state.store().unwrap();
        outcomes
            .iter()
            .map(|outcome| store.record(outcome).unwrap().unwrap())
            .collect()
    }

    #[test]
    fn peer_settings_can_be_explicitly_removed() {
        let existing = ProfileConfig {
            name: "peer".into(),
            display_name: None,
            base_url: "https://peer.example".into(),
            api_key: String::new(),
            extra_headers: Vec::new(),
            timeout_ms: None,
            enabled: true,
            static_models: Vec::new(),
            pricing: crate::configs::TokenRates::default(),
            model_prices: HashMap::new(),
            managed: None,
            copilot: None,
            peer: Some(crate::configs::PeerConfig {
                enabled: true,
                allow_lan: false,
                smart_auto: true,
            }),
            keep_warm: false,
            exclude_models: Vec::new(),
            first_byte_timeout_ms: None,
            tuner: crate::configs::LocalTunerConfig::default(),
            local: None,
            budget_monthly_usd: None,
            quota_cooldown: None,
            bedrock_chat_cache: None,
            data_policy: crate::services::data_policy::DataPolicy::default(),
            provider: None,
            known_quota_requests_per_day: None,
            extra_api_keys: Vec::new(),
        };
        let mut input = profile_input("peer", "https://peer.example", None);
        input.peer = Some(false);
        assert!(peer_profile_settings(&input, Some(&existing)).is_none());
    }

    fn profile_input(name: &str, base_url: &str, api_key: Option<&str>) -> ProfileInput {
        ProfileInput {
            name: name.to_string(),
            display_name: None,
            base_url: base_url.to_string(),
            api_key: api_key.map(str::to_string),
            headers: None,
            timeout_ms: None,
            enabled: None,
            keep_warm: None,
            models: None,
            exclude_models: None,
            peer: None,
            peer_allow_lan: None,
            peer_smart_auto: None,
        }
    }

    fn assert_saved(result: Result<Json<Value>, AppError>) {
        let Json(body) = result.unwrap();
        assert_eq!(body, json!({"ok": true}));
    }

    fn keys(rows: &Value) -> Vec<String> {
        rows.as_array()
            .unwrap()
            .iter()
            .map(|row| row["key"].as_str().unwrap().to_string())
            .collect()
    }

    fn insights_query(range: Option<&str>, profile: Option<&str>) -> InsightsQuery {
        InsightsQuery {
            range: range.map(str::to_string),
            profile: profile.map(str::to_string),
            min_requests: None,
            by: None,
        }
    }

    #[test]
    fn keep_warm_is_pinned_by_either_variable_only() {
        assert!(keep_warm_pinned_by(|key| key == "LLM_HUB_KEEP_WARM"));
        assert!(keep_warm_pinned_by(
            |key| key == "LLM_HUB_KEEP_WARM_IDLE_CAP_MINUTES"
        ));
        assert!(!keep_warm_pinned_by(|_| false));
    }

    #[tokio::test]
    async fn profiles_list_reports_the_keep_warm_settings() {
        let Json(body) = list_profiles(State(state_for(&[]))).await;
        assert_eq!(body["keep_warm"]["enabled"], json!(true));
        assert_eq!(body["keep_warm"]["idle_cap_minutes"], json!(30));
        assert!(body["keep_warm"]["overridden_by_env"].is_boolean());
    }

    #[tokio::test]
    async fn set_keep_warm_refuses_a_cap_below_five_minutes_and_read_only_hubs() {
        let below_minimum = set_keep_warm(
            State(state_for(&[])),
            Json(KeepWarmInput {
                enabled: true,
                idle_cap_minutes: 4,
            }),
        )
        .await;
        assert!(matches!(below_minimum, Err(AppError::BadRequest(_))));

        let above_maximum = set_keep_warm(
            State(state_for(&[])),
            Json(KeepWarmInput {
                enabled: true,
                idle_cap_minutes: u64::MAX,
            }),
        )
        .await;
        assert!(matches!(above_maximum, Err(AppError::BadRequest(_))));

        let read_only = set_keep_warm(
            State(state_for(&[("LLM_HUB_CONFIG_READONLY", "true")])),
            Json(KeepWarmInput {
                enabled: true,
                idle_cap_minutes: 30,
            }),
        )
        .await;
        assert!(matches!(read_only, Err(AppError::ReadOnly)));
    }

    fn token_response(token: &str, copilot: &MockServer) -> ResponseTemplate {
        ResponseTemplate::new(200).set_body_json(json!({
            "token": token,
            "expires_at": 4_000_000_000_u64,
            "refresh_in": 1500,
            "endpoints": {"api": copilot.uri()},
        }))
    }

    async fn probe(state: &AppState, name: &str) -> Value {
        let Json(body) = test_profile(State(state.clone()), UrlPath(name.to_string()))
            .await
            .unwrap();
        body
    }

    #[tokio::test]
    async fn test_profile_counts_a_static_model_server_without_models_route_as_healthy() {
        let upstream = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path(MODELS_PATH))
            .respond_with(ResponseTemplate::new(404))
            .expect(1)
            .mount(&upstream)
            .await;
        let state = state_for(&[
            ("LLM_HUB_PROFILES", "whisper"),
            ("LLM_HUB_WHISPER_BASE_URL", &upstream.uri()),
            ("LLM_HUB_WHISPER_MODELS", "whisper-large-v3"),
        ]);

        let body = probe(&state, "whisper").await;

        assert_eq!(body["ok"], true, "{body}");
        assert_eq!(state.upstream_health().get("whisper").copied(), Some(true));
    }

    #[tokio::test]
    async fn test_profile_sends_the_static_api_key() {
        let upstream = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path(MODELS_PATH))
            .and(header(
                "authorization",
                format!("Bearer {STATIC_KEY}").as_str(),
            ))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({"data": []})))
            .expect(1)
            .mount(&upstream)
            .await;
        let state = state_for(&[
            ("LLM_HUB_PROFILES", "openai"),
            ("LLM_HUB_OPENAI_BASE_URL", &upstream.uri()),
            ("LLM_HUB_OPENAI_API_KEY", STATIC_KEY),
        ]);

        let body = probe(&state, "openai").await;

        assert_eq!(body["ok"], true, "{body}");
        assert_eq!(state.upstream_health().get("openai").copied(), Some(true));
    }

    #[tokio::test]
    async fn test_profile_sends_copilot_auth_and_drops_the_session_on_401() {
        let github = MockServer::start().await;
        let copilot = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path(EXCHANGE_PATH))
            .respond_with(token_response(FIRST_COPILOT_TOKEN, &copilot))
            .up_to_n_times(1)
            .expect(1)
            .mount(&github)
            .await;
        Mock::given(method("GET"))
            .and(path(EXCHANGE_PATH))
            .respond_with(token_response(SECOND_COPILOT_TOKEN, &copilot))
            .expect(1)
            .mount(&github)
            .await;
        Mock::given(method("GET"))
            .and(path(MODELS_PATH))
            .and(header(
                "authorization",
                format!("Bearer {FIRST_COPILOT_TOKEN}").as_str(),
            ))
            .and(header("copilot-integration-id", COPILOT_INTEGRATION_ID))
            .respond_with(ResponseTemplate::new(401))
            .expect(1)
            .mount(&copilot)
            .await;
        Mock::given(method("GET"))
            .and(path(MODELS_PATH))
            .and(header(
                "authorization",
                format!("Bearer {SECOND_COPILOT_TOKEN}").as_str(),
            ))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({"data": []})))
            .expect(1)
            .mount(&copilot)
            .await;
        let state = state_for(&[
            ("LLM_HUB_PROFILES", "copilot"),
            ("LLM_HUB_COPILOT_BASE_URL", DEAD_BASE_URL),
            ("LLM_HUB_COPILOT_AUTH", CopilotFlow::Vscode.auth_value()),
            ("LLM_HUB_COPILOT_GITHUB_API_URL", &github.uri()),
        ]);

        let rejected = probe(&state, "copilot").await;
        let retried = probe(&state, "copilot").await;

        assert_eq!(rejected["status"], 401, "{rejected}");
        assert_eq!(retried["ok"], true, "{retried}");
        let received = copilot.received_requests().await.unwrap();
        assert!(received[0].headers.contains_key(HEADER_API_VERSION));
    }

    #[tokio::test]
    async fn test_profile_reports_an_unknown_profile_as_not_found() {
        let result = test_profile(State(state_for(&[])), UrlPath("ghost".into())).await;

        assert!(matches!(result, Err(AppError::NotFound(_))));
    }

    #[tokio::test]
    async fn test_profile_marks_an_unreachable_upstream_unhealthy() {
        let state = state_for(&[
            ("LLM_HUB_PROFILES", "dead"),
            ("LLM_HUB_DEAD_BASE_URL", DEAD_BASE_URL),
        ]);

        let body = probe(&state, "dead").await;

        assert_eq!(body["ok"], false, "{body}");
        assert!(body["error"].is_string(), "{body}");
        assert_eq!(state.upstream_health().get("dead").copied(), Some(false));
        let flips: Vec<_> = state
            .notifier()
            .list()
            .into_iter()
            .filter(|n| n.source == "health")
            .collect();
        assert_eq!(flips.len(), 1);
        assert!(flips[0].id.starts_with("health:dead:unhealthy:"));
        assert!(
            flips[0].body.starts_with("The test probe"),
            "{}",
            flips[0].body
        );
    }

    #[tokio::test]
    async fn test_profile_reads_a_local_registry_and_starts_no_model() {
        let dir = tempfile::tempdir().unwrap();
        let registry = dir.path().join("registry.txt");
        std::fs::write(&registry, "a|org/a|a.gguf|1|4096\nb|org/b|b.gguf|1|4096\n").unwrap();
        let registry_var = registry.display().to_string();
        let models_var = dir.path().join("models").display().to_string();
        let state = state_for(&[
            ("LLM_HUB_PROFILES", "mac"),
            ("LLM_HUB_MAC_KIND", "local"),
            ("LLM_HUB_MAC_REGISTRY", &registry_var),
            ("LLM_HUB_MAC_MODELS_DIR", &models_var),
            ("LLM_HUB_MAC_LLAMA_BIN", "/nonexistent/llama"),
        ]);
        let missing_file = state.local_pool().acquire("mac", "a").await;
        assert!(
            missing_file.is_err(),
            "a model without its file never starts"
        );

        let body = probe(&state, "mac").await;

        assert_eq!(body["ok"], true, "{body}");
        assert_eq!(body["models"], 2);
        assert_eq!(body["running"], json!([]));
        assert_eq!(state.upstream_health().get("mac").copied(), Some(true));
        assert!(
            state
                .local_pool()
                .snapshot()
                .iter()
                .all(|m| m.pid.is_none())
        );
        let Json(listed) = list_profiles(State(state.clone())).await;
        assert_eq!(listed["profiles"][0]["running"], false);

        std::fs::remove_file(&registry).unwrap();
        let unreadable = probe(&state, "mac").await;
        assert_eq!(unreadable["ok"], false);
        assert!(
            unreadable["error"]
                .as_str()
                .unwrap()
                .starts_with("cannot read the local model registry"),
            "{unreadable}"
        );
        assert_eq!(state.upstream_health().get("mac").copied(), Some(false));
    }

    #[tokio::test]
    async fn profiles_list_masks_keys_and_reports_auth() {
        let state = state_for(&[
            ("LLM_HUB_PROFILES", "groq"),
            ("LLM_HUB_GROQ_BASE_URL", DEAD_BASE_URL),
            ("LLM_HUB_GROQ_API_KEY", "sk-groq-secret-value"),
            ("LLM_HUB_GROQ_DISPLAY_NAME", "Groq Cloud"),
            ("LLM_HUB_GROQ_HEADERS", r#"{"x-org":"me"}"#),
            ("LLM_HUB_MASTER_KEY", "secret"),
        ]);

        let Json(body) = list_profiles(State(state)).await;

        let groq = &body["profiles"][0];
        assert_eq!(groq["name"], "groq");
        assert_eq!(groq["display_name"], "Groq Cloud");
        assert_eq!(groq["headers"], json!({"x-org": "me"}));
        assert_ne!(groq["api_key_masked"], "sk-groq-secret-value");
        assert_eq!(groq["managed"], false);
        assert_eq!(groq["copilot"], false);
        assert_eq!(groq["running"], false);
        assert_eq!(body["auth_enabled"], true);
    }

    #[test]
    fn add_provider_uses_preset_metadata_and_rejects_unknown_names() {
        let dir = tempfile::tempdir().unwrap();
        let env = env_file(&dir, &[]);
        let state = state_with(&[], None);

        let Json(body) = add_provider_in(
            &state,
            ProviderInput {
                provider: "zen".into(),
                api_key: "secret".into(),
                name: Some("private-zen".into()),
                account_id: None,
            },
            &env,
            reload_from(&env),
        )
        .unwrap();

        assert_eq!(body["provider"], "zen");
        assert_eq!(body["profile"], "private-zen");
        let saved = state.config().profile("private-zen").unwrap().clone();
        assert_eq!(saved.data_policy, DataPolicy::NoTrain);
        assert_eq!(saved.provider.as_deref(), Some("zen"));
        let error = add_provider_in(
            &state,
            ProviderInput {
                provider: "unknown".into(),
                api_key: "secret".into(),
                name: None,
                account_id: None,
            },
            &env,
            reload_from(&env),
        )
        .unwrap_err();
        assert!(matches!(error, AppError::BadRequest(_)));
    }

    fn provider_input(provider: &str, key: &str, account: Option<&str>) -> ProviderInput {
        ProviderInput {
            provider: provider.into(),
            api_key: key.into(),
            name: None,
            account_id: account.map(Into::into),
        }
    }

    #[test]
    fn add_provider_refuses_a_blank_key_so_the_preset_stays_off() {
        let dir = tempfile::tempdir().unwrap();
        let env = env_file(&dir, &[]);
        let state = state_with(&[], None);

        let error = add_provider_in(
            &state,
            provider_input("groq", "  ", None),
            &env,
            reload_from(&env),
        )
        .unwrap_err();

        assert!(matches!(error, AppError::BadRequest(_)));
        assert!(state.config().profile("groq").is_none());
    }

    #[test]
    fn add_provider_fills_the_cloudflare_account_id_and_rejects_a_bad_one() {
        let dir = tempfile::tempdir().unwrap();
        let env = env_file(&dir, &[]);
        let state = state_with(&[], None);

        for bad in [None, Some(" "), Some("a/b")] {
            let error = add_provider_in(
                &state,
                provider_input("cloudflare", "k", bad),
                &env,
                reload_from(&env),
            )
            .unwrap_err();
            assert!(matches!(error, AppError::BadRequest(_)));
        }
        let _saved = add_provider_in(
            &state,
            provider_input("cloudflare", "k", Some("abc123")),
            &env,
            reload_from(&env),
        )
        .unwrap();

        let saved = state.config().profile("cloudflare").unwrap().clone();
        assert_eq!(
            saved.base_url,
            "https://api.cloudflare.com/client/v4/accounts/abc123/ai/v1"
        );
        assert_eq!(saved.data_policy, DataPolicy::NoTrain);
    }

    #[test]
    fn upsert_profile_refuses_a_read_only_hub() {
        let state = state_for(&[("LLM_HUB_CONFIG_READONLY", "true")]);
        let dir = tempfile::tempdir().unwrap();
        let env = env_file(&dir, &[]);

        let result = upsert_profile_in(
            &state,
            profile_input("groq", DEAD_BASE_URL, None),
            &env,
            reload_from(&env),
        );

        assert!(matches!(result, Err(AppError::ReadOnly)));
    }

    #[test]
    fn upsert_profile_rejects_bad_names_and_base_urls() {
        let state = state_for(&[]);
        let dir = tempfile::tempdir().unwrap();
        let env = env_file(&dir, &[]);

        for input in [
            profile_input("a/b", DEAD_BASE_URL, None),
            profile_input("  ", DEAD_BASE_URL, None),
            profile_input("groq", "ftp://example.test", None),
        ] {
            let result = upsert_profile_in(&state, input, &env, reload_from(&env));
            assert!(matches!(result, Err(AppError::BadRequest(_))));
        }
        assert_eq!(std::fs::read_to_string(&env).unwrap(), "");
    }

    #[test]
    fn upsert_profile_refuses_an_api_key_for_a_copilot_profile() {
        let state = state_for(&[
            ("LLM_HUB_PROFILES", "copilot"),
            ("LLM_HUB_COPILOT_BASE_URL", DEAD_BASE_URL),
            ("LLM_HUB_COPILOT_AUTH", CopilotFlow::Vscode.auth_value()),
        ]);
        let dir = tempfile::tempdir().unwrap();
        let env = env_file(&dir, &[]);

        let result = upsert_profile_in(
            &state,
            profile_input("copilot", DEAD_BASE_URL, Some("sk-nope")),
            &env,
            reload_from(&env),
        );

        let Err(AppError::BadRequest(message)) = result else {
            panic!("expected a bad request");
        };
        assert!(message.contains("LLM_HUB_COPILOT_AUTH"), "{message}");
    }

    #[test]
    fn upsert_profile_saves_a_new_profile_and_keeps_its_key_on_update() {
        let state = state_for(&[]);
        let dir = tempfile::tempdir().unwrap();
        let env = env_file(&dir, &[]);
        let mut created = profile_input("groq", "https://api.groq.test/v1/", Some("sk-groq"));
        created.display_name = Some("  Groq  ".into());
        created.timeout_ms = Some(30_000);
        created.keep_warm = Some(false);
        created.models = Some(vec!["llama".into()]);

        assert_saved(upsert_profile_in(&state, created, &env, reload_from(&env)));
        let mut renamed = profile_input("groq", "https://api.groq.test/v2", Some(""));
        renamed.display_name = Some("   ".into());
        assert_saved(upsert_profile_in(&state, renamed, &env, reload_from(&env)));

        let config = state.config();
        let groq = config.profile("groq").unwrap();
        assert_eq!(groq.base_url, "https://api.groq.test/v2");
        assert_eq!(groq.api_key, "sk-groq");
        assert_eq!(groq.display_name, None);
        assert!(!groq.keep_warm);
        assert!(groq.enabled);
    }

    #[test]
    fn upsert_profile_saves_exclude_models_and_keeps_them_when_omitted() {
        let state = state_for(&[]);
        let dir = tempfile::tempdir().unwrap();
        let env = env_file(&dir, &[]);
        let mut created = profile_input("groq", "https://api.groq.test/v1", None);
        created.exclude_models = Some(vec![" gpt-4* ".into(), "  ".into()]);
        assert_saved(upsert_profile_in(&state, created, &env, reload_from(&env)));
        assert_eq!(
            state.config().profile("groq").unwrap().exclude_models,
            ["gpt-4*"]
        );

        let omitted = profile_input("groq", "https://api.groq.test/v1", None);
        assert_saved(upsert_profile_in(&state, omitted, &env, reload_from(&env)));
        assert_eq!(
            state.config().profile("groq").unwrap().exclude_models,
            ["gpt-4*"]
        );

        let mut cleared = profile_input("groq", "https://api.groq.test/v1", None);
        cleared.exclude_models = Some(vec![]);
        assert_saved(upsert_profile_in(&state, cleared, &env, reload_from(&env)));
        assert!(
            state
                .config()
                .profile("groq")
                .unwrap()
                .exclude_models
                .is_empty()
        );
    }

    #[test]
    fn upsert_profile_reports_an_unwritable_env_file() {
        let state = state_for(&[]);
        let dir = tempfile::tempdir().unwrap();

        let result = upsert_profile_in(
            &state,
            profile_input("groq", DEAD_BASE_URL, None),
            dir.path(),
            reload_from(dir.path()),
        );

        assert!(matches!(result, Err(AppError::Internal(_))));
    }

    #[test]
    fn delete_profile_removes_it_and_reloads() {
        let vars = [
            ("LLM_HUB_PROFILES", "a,b"),
            ("LLM_HUB_A_BASE_URL", DEAD_BASE_URL),
            ("LLM_HUB_B_BASE_URL", DEAD_BASE_URL),
        ];
        let state = state_for(&vars);
        let dir = tempfile::tempdir().unwrap();
        let env = env_file(&dir, &vars);

        assert_saved(delete_profile_in(&state, "a", &env, reload_from(&env)));

        let config = state.config();
        assert!(config.profile("a").is_none());
        assert!(config.profile("b").is_some());
    }

    #[test]
    fn delete_profile_refuses_unknown_profiles_and_read_only_hubs() {
        let dir = tempfile::tempdir().unwrap();
        let env = env_file(&dir, &[]);

        let missing = delete_profile_in(&state_for(&[]), "ghost", &env, reload_from(&env));
        let read_only = delete_profile_in(
            &state_for(&[("LLM_HUB_CONFIG_READONLY", "true")]),
            "ghost",
            &env,
            reload_from(&env),
        );

        assert!(matches!(missing, Err(AppError::NotFound(_))));
        assert!(matches!(read_only, Err(AppError::ReadOnly)));
    }

    #[test]
    fn set_default_fallbacks_saves_the_trimmed_chain() {
        let state = state_for(&[]);
        let dir = tempfile::tempdir().unwrap();
        let env = env_file(&dir, &[]);
        let input = FallbacksInput {
            fallbacks: vec![" a/m1 ".into(), "b/m2".into()],
        };

        assert_saved(set_default_fallbacks_in(
            &state,
            &input,
            &env,
            reload_from(&env),
        ));

        assert_eq!(state.config().default_fallbacks, vec!["a/m1", "b/m2"]);
    }

    type SavedChanges = std::sync::Arc<std::sync::Mutex<Vec<(ConfigKind, Option<String>)>>>;

    /// Rejects the kinds it is built with, and notes every change it sees saved.
    struct ConfigGate {
        rejects: Vec<ConfigKind>,
        saved: SavedChanges,
    }

    impl crate::ext::Extension for ConfigGate {
        fn name(&self) -> &'static str {
            "config-gate"
        }

        fn on_config_change(&self, ctx: &crate::ext::ConfigChangeCtx<'_>) -> crate::ext::Flow {
            if self.rejects.contains(&ctx.kind()) {
                crate::ext::Flow::reject(403, "settings are frozen")
            } else {
                crate::ext::Flow::Continue
            }
        }

        fn on_config_changed(&self, ctx: &crate::ext::ConfigChangeCtx<'_>) {
            self.saved
                .lock()
                .unwrap()
                .push((ctx.kind(), ctx.subject().map(str::to_owned)));
        }
    }

    fn gate_state(state: &AppState, rejects: Vec<ConfigKind>) -> SavedChanges {
        let saved = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let mut all = crate::ext::builtin::builtins();
        all.push(std::sync::Arc::new(ConfigGate {
            rejects,
            saved: std::sync::Arc::clone(&saved),
        }));
        state.set_extensions(crate::ext::ExtensionSet::new(all));
        saved
    }

    #[test]
    fn an_extension_can_stop_a_settings_save_and_sees_the_ones_that_succeed() {
        let state = state_for(&[]);
        let saved = gate_state(&state, vec![ConfigKind::DefaultFallbacks]);
        let dir = tempfile::tempdir().unwrap();
        let env = env_file(&dir, &[]);
        let input = FallbacksInput {
            fallbacks: vec!["a/m1".into()],
        };

        let stopped = set_default_fallbacks_in(&state, &input, &env, reload_from(&env));
        let allowed = set_keep_warm_in(
            &state,
            &KeepWarmInput {
                enabled: true,
                idle_cap_minutes: 30,
            },
            &env,
            reload_from(&env),
        );

        assert!(matches!(
            stopped,
            Err(AppError::Rejected(axum::http::StatusCode::FORBIDDEN, _))
        ));
        assert!(state.config().default_fallbacks.is_empty());
        assert_saved(allowed);
        assert_eq!(*saved.lock().unwrap(), [(ConfigKind::KeepWarm, None)]);
    }

    #[test]
    fn a_failed_save_does_not_reach_the_changed_phase() {
        let state = state_for(&[("LLM_HUB_CONFIG_READONLY", "true")]);
        let saved = gate_state(&state, Vec::new());
        let dir = tempfile::tempdir().unwrap();
        let env = env_file(&dir, &[]);
        let input = FallbacksInput {
            fallbacks: vec!["a/m1".into()],
        };

        let result = set_default_fallbacks_in(&state, &input, &env, reload_from(&env));

        assert!(matches!(result, Err(AppError::ReadOnly)));
        assert!(saved.lock().unwrap().is_empty());
    }

    #[test]
    fn profile_prices_and_delete_saves_name_their_subject() {
        let state = state_for(&[]);
        let saved = gate_state(&state, Vec::new());
        let dir = tempfile::tempdir().unwrap();
        let env = env_file(&dir, &[]);

        assert_saved(upsert_profile_in(
            &state,
            profile_input(" groq ", "https://api.groq.com/openai/v1", Some("gsk_x")),
            &env,
            reload_from(&env),
        ));
        assert_saved(set_copilot_prices_in(
            &state,
            &CopilotPricesInput { refresh_secs: 3600 },
            &env,
            reload_from(&env),
        ));
        assert_saved(delete_profile_in(&state, "groq", &env, reload_from(&env)));

        assert_eq!(
            *saved.lock().unwrap(),
            [
                (ConfigKind::ProfileSaved, Some("groq".to_owned())),
                (ConfigKind::CopilotPrices, None),
                (ConfigKind::ProfileDeleted, Some("groq".to_owned())),
            ]
        );
    }

    #[tokio::test]
    async fn api_key_changes_pass_the_config_phases() {
        let (_dir, state) = persistent_state("sqlite", &[]);
        let saved = gate_state(&state, vec![ConfigKind::ApiKeyDeleted]);

        let Json(created) = create_api_key(
            State(state.clone()),
            Json(ApiKeyInput { name: "ci".into() }),
        )
        .await
        .unwrap();
        assert_eq!(created["name"], "ci");
        let stopped = delete_api_key(State(state.clone()), UrlPath("ci".into())).await;

        assert!(matches!(
            stopped,
            Err(AppError::Rejected(axum::http::StatusCode::FORBIDDEN, _))
        ));
        assert_eq!(
            *saved.lock().unwrap(),
            [(ConfigKind::ApiKeyCreated, Some("ci".to_owned()))]
        );
        assert_eq!(state.api_key_hashes().len(), 1);
    }

    #[test]
    fn set_default_fallbacks_rejects_empty_entries_and_read_only_hubs() {
        let dir = tempfile::tempdir().unwrap();
        let env = env_file(&dir, &[]);
        let input = FallbacksInput {
            fallbacks: vec![" ".into()],
        };

        let invalid = set_default_fallbacks_in(&state_for(&[]), &input, &env, reload_from(&env));
        let read_only = set_default_fallbacks_in(
            &state_for(&[("LLM_HUB_CONFIG_READONLY", "true")]),
            &input,
            &env,
            reload_from(&env),
        );

        assert!(matches!(invalid, Err(AppError::BadRequest(_))));
        assert!(matches!(read_only, Err(AppError::ReadOnly)));
    }

    #[test]
    fn set_copilot_prices_saves_the_refresh_interval() {
        let state = state_for(&[]);
        let dir = tempfile::tempdir().unwrap();
        let env = env_file(&dir, &[]);
        let input = CopilotPricesInput { refresh_secs: 600 };

        assert_saved(set_copilot_prices_in(
            &state,
            &input,
            &env,
            reload_from(&env),
        ));

        assert_eq!(
            state.config().copilot_prices_refresh,
            Some(std::time::Duration::from_mins(10))
        );
    }

    #[test]
    fn set_copilot_prices_refuses_a_read_only_hub() {
        let dir = tempfile::tempdir().unwrap();
        let env = env_file(&dir, &[]);

        let result = set_copilot_prices_in(
            &state_for(&[("LLM_HUB_CONFIG_READONLY", "true")]),
            &CopilotPricesInput { refresh_secs: 0 },
            &env,
            reload_from(&env),
        );

        assert!(matches!(result, Err(AppError::ReadOnly)));
    }

    #[test]
    fn set_media_fallback_saves_the_switch_and_models_and_checks_them() {
        let state = state_for(&[]);
        let dir = tempfile::tempdir().unwrap();
        let env = env_file(&dir, &[]);
        let input = MediaFallbackInput {
            enabled: true,
            skip: true,
            vision_model: " local/eye ".to_owned(),
            stt_model: String::new(),
        };

        assert_saved(set_media_fallback_in(
            &state,
            &input,
            &env,
            reload_from(&env),
        ));

        let config = state.config();
        assert!(config.media_fallback.enabled);
        assert!(config.media_fallback.skip);
        assert_eq!(
            config
                .media_fallback
                .vision_model
                .as_ref()
                .map(ModelId::qualified),
            Some("local/eye".to_owned())
        );
        assert!(config.media_fallback.stt_model.is_none());

        let bad = MediaFallbackInput {
            stt_model: "no-slash".to_owned(),
            ..input.clone()
        };
        let result = set_media_fallback_in(&state, &bad, &env, reload_from(&env));
        assert!(matches!(result, Err(AppError::BadRequest(_))));

        let read_only = set_media_fallback_in(
            &state_for(&[("LLM_HUB_CONFIG_READONLY", "true")]),
            &input,
            &env,
            reload_from(&env),
        );
        assert!(matches!(read_only, Err(AppError::ReadOnly)));
    }

    #[tokio::test]
    async fn set_media_fallback_route_refuses_a_read_only_hub() {
        let result = set_media_fallback(
            State(state_for(&[("LLM_HUB_CONFIG_READONLY", "true")])),
            Json(MediaFallbackInput {
                enabled: false,
                skip: false,
                vision_model: String::new(),
                stt_model: String::new(),
            }),
        )
        .await;
        assert!(matches!(result, Err(AppError::ReadOnly)));
    }

    #[tokio::test]
    async fn profiles_list_reports_the_media_fallback_settings() {
        let Json(body) = list_profiles(State(state_for(&[]))).await;
        assert_eq!(body["media_fallback"]["enabled"], json!(false));
        assert_eq!(body["media_fallback"]["skip"], json!(false));
        assert_eq!(
            body["media_fallback"]["vision_model"],
            json!("llama_swap/muse-glimmer-30b")
        );
        assert_eq!(body["media_fallback"]["stt_model"], Value::Null);
        assert!(media_fallback_pinned_by(
            |key| key == "LLM_HUB_MEDIA_FALLBACK_STT_MODEL"
        ));
        assert!(!media_fallback_pinned_by(|_| false));
    }

    #[test]
    fn set_keep_warm_saves_the_switch_and_idle_cap() {
        let state = state_for(&[]);
        let dir = tempfile::tempdir().unwrap();
        let env = env_file(&dir, &[]);
        let input = KeepWarmInput {
            enabled: false,
            idle_cap_minutes: 10,
        };

        assert_saved(set_keep_warm_in(&state, &input, &env, reload_from(&env)));

        let config = state.config();
        assert!(!config.keep_warm.enabled);
        assert_eq!(config.keep_warm.idle_cap.as_secs(), 600);
    }

    #[test]
    fn since_for_range_maps_each_label_to_its_lower_bound() {
        let now = 100 * 86_400_000;

        assert!(since_for_range("today", now).unwrap().unwrap() <= now);
        assert_eq!(since_for_range("1d", now).unwrap(), Some(now - 86_400_000));
        assert_eq!(
            since_for_range("7d", now).unwrap(),
            Some(now - 7 * 86_400_000)
        );
        assert_eq!(
            since_for_range("30d", now).unwrap(),
            Some(now - 30 * 86_400_000)
        );
        assert_eq!(since_for_range("all", now).unwrap(), None);
        assert!(matches!(
            since_for_range("90d", now),
            Err(AppError::BadRequest(_))
        ));
    }

    fn stats_query(range: Option<&str>, profile: Option<&str>, model: Option<&str>) -> StatsQuery {
        StatsQuery {
            range: range.map(str::to_string),
            profile: profile.map(str::to_string),
            model: model.map(str::to_string),
            routed_by: Some(" ".into()),
        }
    }

    #[tokio::test]
    async fn live_stats_narrow_rows_to_the_profile_and_model_filters() {
        let state = state_for(&[]);
        state.stats().record(&outcome("a/m1", 200));
        state.stats().record(&outcome("b/m2", 200));

        let Json(by_profile) = stats(
            State(state.clone()),
            Query(stats_query(None, Some(" a "), None)),
        )
        .await
        .unwrap();
        let Json(by_model) = stats(State(state), Query(stats_query(None, None, Some("b/m2"))))
            .await
            .unwrap();

        assert_eq!(keys(&by_profile["profiles"]), vec!["a"]);
        assert_eq!(keys(&by_profile["models"]), vec!["a/m1"]);
        assert_eq!(keys(&by_model["models"]), vec!["b/m2"]);
        assert_eq!(by_model["by_tier_role"], json!([]));
    }

    #[tokio::test]
    async fn stats_fall_back_to_live_without_persistence() {
        let Json(body) = stats(
            State(state_for(&[])),
            Query(stats_query(Some("7d"), None, None)),
        )
        .await
        .unwrap();

        assert_eq!(body["range"], "live");
        assert_eq!(body["filterable"], false);
        assert_eq!(body["overview"]["persisted"], false);
    }

    #[tokio::test]
    async fn stored_stats_read_the_window_from_the_store() {
        let (_dir, state) = persistent_state("sqlite", &[]);
        record(&state, &[outcome("a/m1", 200), outcome("a/m1", 500)]);

        let Json(body) = stats(
            State(state),
            Query(stats_query(Some("7d"), Some("a"), Some("a/m1"))),
        )
        .await
        .unwrap();

        assert_eq!(body["range"], "7d");
        assert_eq!(body["overview"]["requests"], 2);
        assert_eq!(body["overview"]["errors"], 1);
        assert!(body["by_tier_role"].is_array());
    }

    #[tokio::test]
    async fn stored_stats_keep_live_range_and_reject_unknown_ranges() {
        let (_dir, state) = persistent_state("sqlite", &[]);

        let Json(live) = stats(State(state.clone()), Query(stats_query(None, None, None)))
            .await
            .unwrap();
        let unknown = stats(State(state), Query(stats_query(Some("90d"), None, None))).await;

        assert_eq!(live["range"], "live");
        assert_eq!(live["persistent"], true);
        assert_eq!(live["overview"]["persisted"], true);
        assert!(matches!(unknown, Err(AppError::BadRequest(_))));
    }

    #[tokio::test]
    async fn persistence_off_refuses_the_history_endpoints() {
        let state = state_for(&[]);

        let usage = usage(State(state.clone())).await;
        let errors = errors(State(state.clone()), Query(ErrorsQuery::default())).await;
        let resolve = resolve_errors(
            State(state.clone()),
            Json(ResolveErrorsInput {
                ids: vec![1],
                solved: true,
            }),
        )
        .await;
        let create = create_api_key(
            State(state.clone()),
            Json(ApiKeyInput { name: "ci".into() }),
        )
        .await;
        let delete = delete_api_key(State(state.clone()), UrlPath("ci".into())).await;
        let insights = insights(State(state), Query(InsightsQuery::default())).await;

        for result in [usage, errors, resolve, create, delete, insights] {
            assert!(matches!(result, Err(AppError::BadRequest(_))));
        }
    }

    #[tokio::test]
    async fn usage_reports_stored_requests() {
        let (_dir, state) = persistent_state("sqlite", &[]);
        record(
            &state,
            &[
                outcome("a/m1", 200),
                outcome("a/m1", 502),
                outcome("a/m1", 429),
            ],
        );

        let Json(body) = usage(State(state)).await.unwrap();

        assert_eq!(body["total_requests"], 2);
        assert_eq!(body["total_errors"], 1);
        assert_eq!(body["recent"][0]["failure_class"], "quota");
        assert_eq!(body["recent"][1]["failure_class"], "real");
        assert!(body["recent"][2].get("failure_class").is_none());
    }

    #[tokio::test]
    async fn errors_count_open_failures_until_they_are_resolved() {
        let (_dir, state) = persistent_state("sqlite", &[]);
        let ids = record(
            &state,
            &[
                outcome("a/m1", 200),
                outcome("a/m1", 500),
                outcome("b/m2", 429),
            ],
        );

        let Json(solved) = resolve_errors(
            State(state.clone()),
            Json(ResolveErrorsInput {
                ids: vec![ids[1]],
                solved: true,
            }),
        )
        .await
        .unwrap();
        let Json(report) = errors(
            State(state.clone()),
            Query(ErrorsQuery {
                category: None,
                range: Some("all".into()),
            }),
        )
        .await
        .unwrap();
        let Json(reopened) = resolve_errors(
            State(state),
            Json(ResolveErrorsInput {
                ids: vec![ids[1]],
                solved: false,
            }),
        )
        .await
        .unwrap();

        assert_eq!(solved, json!({"updated": 1, "solved": true}));
        assert_eq!(report["range"], "all");
        assert_eq!(report["total_errors"], 2);
        assert_eq!(report["open_errors"], 0);
        assert_eq!(report["real_errors"], 1);
        assert_eq!(report["warning_errors"], 1);
        assert_eq!(report["quota_errors"], 1);
        assert_eq!(report["recent"][0]["class"], "quota");
        assert_eq!(report["recent"].as_array().unwrap().len(), 2);
        assert_eq!(reopened, json!({"updated": 1, "solved": false}));
    }

    #[tokio::test]
    async fn full_window_counts_survive_recent_and_group_limits() {
        let (_dir, state) = persistent_state("sqlite", &[]);
        let mut rows = vec![outcome("a/m", 401)];
        for index in 0..220 {
            let mut row = outcome("a/m", 502);
            row.error = Some(format!("Invalid model: m{index}"));
            rows.push(row);
        }
        record(&state, &rows);
        let Json(real) = errors(
            State(state.clone()),
            Query(ErrorsQuery {
                range: Some("all".into()),
                category: Some("errors".into()),
            }),
        )
        .await
        .unwrap();
        assert_eq!(real["recent"][0]["status"], 401);
        assert_eq!(real["groups"].as_array().unwrap().len(), 1);
        assert_eq!(real["warning_errors"], 220);
        let Json(report) = errors(
            State(state),
            Query(ErrorsQuery {
                category: Some("invalid_model".into()),
                range: Some("all".into()),
            }),
        )
        .await
        .unwrap();
        assert_eq!(report["total_errors"], 221);
        assert_eq!(report["open_errors"], 1);
        assert_eq!(report["warning_errors"], 220);
        assert_eq!(report["recent"].as_array().unwrap().len(), 200);
        assert_eq!(report["groups"][0]["sample_status"], 502);
        assert_eq!(report["groups"].as_array().unwrap().len(), MAX_ERROR_GROUPS);
        assert_eq!(report["invalid_model_errors"], 220);
        assert_eq!(report["groups"][0]["class"], "invalid_model");
    }

    #[tokio::test]
    async fn errors_accept_each_window_and_reject_unknown_ones() {
        let (_dir, state) = persistent_state("sqlite", &[]);
        record(&state, &[outcome("a/m1", 500)]);

        for range in [None, Some("1d"), Some("7d"), Some("30d")] {
            let Json(body) = errors(
                State(state.clone()),
                Query(ErrorsQuery {
                    category: None,
                    range: range.map(str::to_string),
                }),
            )
            .await
            .unwrap();
            assert_eq!(body["total_errors"], 1, "{range:?}");
        }
        let unknown = errors(
            State(state),
            Query(ErrorsQuery {
                category: None,
                range: Some("90d".into()),
            }),
        )
        .await;
        assert!(matches!(unknown, Err(AppError::BadRequest(_))));
    }

    #[tokio::test]
    async fn historical_provider_failures_are_filtered_by_status_and_reason() {
        let (_dir, state) = persistent_state("sqlite", &[]);
        for (status, reason) in [
            (503, "[{\nHigh demand; try again later"),
            (400, "Function id 'x': DEGRADED function cannot be invoked"),
            (404, "Provider returned error"),
            (429, "Provider returned error"),
            (404, "Function 'x': Not found for account 'a'"),
            (
                404,
                "Function id 'x': Specified function in account 'a' is not found",
            ),
            (404, "404 page not found"),
            (400, "The model requires a non-empty 'tools' array"),
            (400, "Bad request"),
            (401, "Provider returned error"),
            (422, "input rejected by content safety screening"),
            (500, "Provider returned error"),
            (599, "timeout"),
            (503, "timeout during high demand"),
            (404, "docs page not found"),
        ] {
            let mut row = outcome("a/m", status);
            row.error = Some(reason.into());
            record(&state, &[row]);
        }
        for (category, count) in [
            ("unavailable", 3),
            ("unsupported", 1),
            ("invalid_model", 3),
            ("quota", 1),
            ("errors", 7),
        ] {
            let query = ErrorsQuery {
                category: Some(category.into()),
                ..Default::default()
            };
            let Json(body) = errors(State(state.clone()), Query(query)).await.unwrap();
            assert_eq!(body["total_errors"], 15);
            assert_eq!(body["open_errors"], 7);
            assert_eq!(body["warning_errors"], 8);
            assert_eq!(body["unavailable_errors"], 3);
            assert_eq!(body["unsupported_errors"], 1);
            assert_eq!(body["recent"].as_array().unwrap().len(), count);
            let class = if category == "errors" {
                "real"
            } else {
                category
            };
            for key in ["recent", "groups"] {
                assert!(
                    body[key]
                        .as_array()
                        .unwrap()
                        .iter()
                        .all(|row| row["class"] == class)
                );
            }
        }
    }

    #[tokio::test]
    async fn payment_required_and_spent_credits_stay_out_of_quota() {
        let (_dir, state) = persistent_state("sqlite", &[]);
        for (status, reason) in [
            (402, "You need a subscription to access this API."),
            (400, "budget_exceeded"),
            (429, "Insufficient balance. Please recharge."),
            (429, "Rate limit exceeded"),
            (400, "Subscription required to access the API"),
            (402, "HTTP 402; retried on the next fallback"),
        ] {
            let mut row = outcome("a/m", status);
            row.error = Some(reason.into());
            record(&state, &[row]);
        }
        for (category, count) in [("budget", 3), ("quota", 1)] {
            let query = ErrorsQuery {
                category: Some(category.into()),
                ..Default::default()
            };
            let Json(body) = errors(State(state.clone()), Query(query)).await.unwrap();
            assert_eq!(body["total_errors"], 6);
            assert_eq!(body["open_errors"], 1);
            assert_eq!(body["recovered_errors"], 1);
            assert_eq!(body["warning_errors"], 4);
            assert_eq!(body["budget_errors"], 3);
            assert_eq!(body["quota_errors"], 1);
            assert_eq!(body["groups"][0]["class"], category);
            assert_eq!(body["groups"][0]["count"], count);
            let recent = body["recent"].as_array().unwrap();
            assert_eq!(recent.len(), count);
            assert!(recent.iter().all(|row| row["class"] == category));
        }
    }

    #[tokio::test]
    async fn mixed_signatures_keep_counts_and_group_actions_separate() {
        let (_dir, state) = persistent_state("sqlite", &[]);
        let read = || errors(State(state.clone()), Query(ErrorsQuery::default()));
        for signature in ["[{", "Provider returned error"] {
            for status in [500, 429, 429] {
                let mut row = outcome("a/m", status);
                row.error = Some(signature.into());
                record(&state, &[row]);
            }
        }
        let Json(report) = read().await.unwrap();
        assert_eq!(report["total_errors"], 6);
        assert_eq!(report["open_errors"], 2);
        assert_eq!(report["warning_errors"], 4);
        let groups = report["groups"].as_array().unwrap();
        assert_eq!(groups.len(), 4);
        for signature in ["[{", "Provider returned error"] {
            for (class, status, count) in [("real", 500, 1), ("quota", 429, 2)] {
                let group = groups
                    .iter()
                    .find(|g| g["signature"] == signature && g["class"] == class)
                    .unwrap();
                assert_eq!(group["count"], count);
                assert_eq!(group["sample_status"], status);
            }
            let change = |class, solved| {
                resolve_error_group(
                    State(state.clone()),
                    Json(ResolveErrorGroupInput {
                        signature: signature.into(),
                        range: None,
                        class,
                        solved,
                    }),
                )
            };
            let Json(result) = change(None, true).await.unwrap();
            assert_eq!(result["updated"], 1);
            let Json(solved) = read().await.unwrap();
            assert_eq!(solved["open_errors"], 1);
            assert!(
                solved["groups"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .filter(|g| g["class"] == "quota")
                    .all(|g| g["open"] == 2)
            );
            let Json(result) = change(Some(ErrorClass::Real), false).await.unwrap();
            assert_eq!(result["updated"], 1);
            let Json(reopened) = read().await.unwrap();
            assert_eq!(reopened["open_errors"], 2);
            assert_eq!(reopened["warning_errors"], 4);
        }
    }

    #[tokio::test]
    async fn errors_group_by_signature_and_resolve_a_whole_group() {
        let (_dir, state) = persistent_state("sqlite", &[]);
        let mut first = outcome("a/m1", 400);
        first.error = Some("prompt token count of 1150005 exceeds the limit of 922000".into());
        let mut second = outcome("b/m2", 400);
        second.error = Some("prompt token count of 2300066 exceeds the limit of 372000".into());
        record(&state, &[first, second, outcome("a/m1", 502)]);
        let all = || ErrorsQuery {
            category: None,
            range: Some("all".into()),
        };

        let Json(report) = errors(State(state.clone()), Query(all())).await.unwrap();
        let groups = report["groups"].as_array().unwrap();
        assert_eq!(groups.len(), 2);
        assert_eq!(report["recent"].as_array().unwrap().len(), 3);
        let signature = "prompt token count of <n> exceeds the limit of <n>";
        assert_eq!(groups[0]["signature"], signature);
        assert_eq!(groups[0]["count"], 2);
        assert_eq!(groups[0]["open"], 2);
        assert_eq!(groups[0]["model_count"], 2);

        let resolve = |solved| {
            resolve_error_group(
                State(state.clone()),
                Json(ResolveErrorGroupInput {
                    class: Some(ErrorClass::Real),
                    signature: signature.into(),
                    range: Some("all".into()),
                    solved,
                }),
            )
        };
        let Json(solved) = resolve(true).await.unwrap();
        assert_eq!(solved, json!({"updated": 2, "solved": true}));
        let Json(report) = errors(State(state.clone()), Query(all())).await.unwrap();
        assert_eq!(report["open_errors"], 1);
        assert_eq!(report["groups"][0]["resolved"], 2);

        let Json(again) = resolve(true).await.unwrap();
        assert_eq!(again["updated"], 0);
        let Json(reopened) = resolve(false).await.unwrap();
        assert_eq!(reopened, json!({"updated": 2, "solved": false}));
    }

    #[tokio::test]
    async fn resolve_error_group_rejects_bad_input_and_stores_without_ids() {
        let input = |signature: &str, range: Option<&str>| {
            Json(ResolveErrorGroupInput {
                class: None,
                signature: signature.into(),
                range: range.map(str::to_string),
                solved: true,
            })
        };
        let off = resolve_error_group(State(state_for(&[])), input("x", None)).await;
        let (_dir, state) = persistent_state("sqlite", &[]);
        let blank = resolve_error_group(State(state.clone()), input(" ", None)).await;
        let range = resolve_error_group(State(state), input("x", Some("90d"))).await;
        let (_json_dir, json_state) = persistent_state("json", &[]);
        let json = resolve_error_group(State(json_state), input("x", Some("1d"))).await;

        for result in [off, blank, range] {
            assert!(matches!(result, Err(AppError::BadRequest(_))));
        }
        assert!(matches!(json, Err(AppError::Internal(_))));
        let parsed: ResolveErrorGroupInput =
            serde_json::from_value(json!({"signature": "x"})).unwrap();
        assert!(parsed.solved);
    }

    #[tokio::test]
    async fn resolve_errors_bounds_the_id_list() {
        let (_dir, state) = persistent_state("sqlite", &[]);

        let empty = resolve_errors(
            State(state.clone()),
            Json(ResolveErrorsInput {
                ids: Vec::new(),
                solved: true,
            }),
        )
        .await;
        let too_many = resolve_errors(
            State(state),
            Json(ResolveErrorsInput {
                ids: (0..=i64::try_from(MAX_RESOLVE_IDS).unwrap()).collect(),
                solved: true,
            }),
        )
        .await;

        assert!(matches!(empty, Err(AppError::BadRequest(_))));
        assert!(matches!(too_many, Err(AppError::BadRequest(_))));
    }

    #[tokio::test]
    async fn resolve_errors_reports_a_store_without_row_ids() {
        let (_dir, state) = persistent_state("json", &[]);

        let result = resolve_errors(
            State(state),
            Json(ResolveErrorsInput {
                ids: vec![1],
                solved: true,
            }),
        )
        .await;

        assert!(matches!(result, Err(AppError::Internal(_))));
    }

    #[tokio::test]
    async fn api_keys_are_listed_without_persistence_as_empty() {
        let Json(body) = list_api_keys(State(state_for(&[]))).await.unwrap();

        assert_eq!(body, json!({"persistent": false, "keys": []}));
    }

    #[tokio::test]
    async fn api_keys_are_created_once_listed_masked_and_deleted() {
        let (_dir, state) = persistent_state("sqlite", &[]);

        let Json(created) = create_api_key(
            State(state.clone()),
            Json(ApiKeyInput {
                name: " ci ".into(),
            }),
        )
        .await
        .unwrap();
        let duplicate = create_api_key(
            State(state.clone()),
            Json(ApiKeyInput { name: "ci".into() }),
        )
        .await;
        let Json(listed) = list_api_keys(State(state.clone())).await.unwrap();
        let hashes_after_create = state.api_key_hashes().len();
        assert_saved(delete_api_key(State(state.clone()), UrlPath("ci".into())).await);
        let Json(after_delete) = list_api_keys(State(state.clone())).await.unwrap();

        let key = created["key"].as_str().unwrap();
        assert_eq!(created["name"], "ci");
        assert!(key.starts_with("sk-hub-"), "{key}");
        assert_eq!(key.len(), "sk-hub-".len() + 48);
        assert!(matches!(duplicate, Err(AppError::BadRequest(_))));
        assert_eq!(listed["keys"][0]["name"], "ci");
        assert_ne!(listed["keys"][0]["masked"], key);
        assert_eq!(listed["keys"][0]["enabled"], true);
        assert_eq!(hashes_after_create, 1);
        assert_eq!(after_delete["keys"], json!([]));
        assert!(state.api_key_hashes().is_empty());
    }

    #[tokio::test]
    async fn create_api_key_rejects_a_blank_name() {
        let (_dir, state) = persistent_state("sqlite", &[]);

        let result = create_api_key(State(state), Json(ApiKeyInput { name: "  ".into() })).await;

        assert!(matches!(result, Err(AppError::BadRequest(_))));
    }

    fn alias_served() -> HashSet<String> {
        ["openai/gpt-4o", "anthropic/claude-opus-4.5"]
            .into_iter()
            .map(str::to_owned)
            .collect()
    }

    fn alias_input(name: &str, target: &str) -> AliasInput {
        AliasInput {
            name: name.into(),
            target: target.into(),
        }
    }

    #[tokio::test]
    async fn aliases_are_created_listed_updated_and_deleted() {
        let (_dir, state) = persistent_state("sqlite", &[]);
        let served = alias_served();

        let Json(created) = create_alias_apply(
            &state,
            &alias_input(" opus ", " anthropic/claude-opus-4.5 "),
            &served,
        )
        .unwrap();
        let Json(listed) = list_aliases(State(state.clone())).await.unwrap();
        let Json(updated) = update_alias_apply(
            &state,
            "opus",
            &AliasUpdateInput {
                target: "openai/gpt-4o".into(),
            },
            &served,
        )
        .unwrap();
        assert_eq!(
            state.resolve_alias("opus").as_deref(),
            Some("openai/gpt-4o")
        );
        let Json(deleted) = delete_alias_apply(&state, "opus").unwrap();

        assert_eq!(created["name"], "opus");
        assert_eq!(created["target"], "anthropic/claude-opus-4.5");
        assert_eq!(listed["persistent"], true);
        assert_eq!(listed["aliases"][0]["name"], "opus");
        assert_eq!(updated["target"], "openai/gpt-4o");
        assert_eq!(deleted["ok"], true);
        assert_eq!(state.resolve_alias("opus"), None);
        assert!(matches!(
            delete_alias_apply(&state, "opus"),
            Err(AppError::NotFound(_))
        ));
    }

    #[tokio::test]
    async fn alias_validation_rejects_duplicates_shadows_and_unknown_targets() {
        let (_dir, state) = persistent_state("sqlite", &[]);
        let mut served = alias_served();
        served.insert("taken".to_owned());

        let duplicate = || alias_input("opus", "openai/gpt-4o");
        let _ = create_alias_apply(&state, &duplicate(), &served).unwrap();
        let cases = [
            create_alias_apply(&state, &duplicate(), &served),
            create_alias_apply(&state, &alias_input("taken", "openai/gpt-4o"), &served),
            create_alias_apply(&state, &alias_input("bad/name", "openai/gpt-4o"), &served),
            create_alias_apply(&state, &alias_input("x", "unknown/model"), &served),
            create_alias_apply(&state, &alias_input("y", "bare-model"), &served),
            update_alias_apply(
                &state,
                "opus",
                &AliasUpdateInput {
                    target: "opus".into(),
                },
                &served,
            ),
            update_alias_apply(
                &state,
                "missing",
                &AliasUpdateInput {
                    target: "openai/gpt-4o".into(),
                },
                &served,
            ),
        ];

        assert!(matches!(cases[0], Err(AppError::Conflict(_))));
        assert!(matches!(cases[1], Err(AppError::BadRequest(_))));
        assert!(matches!(cases[2], Err(AppError::BadRequest(_))));
        assert!(matches!(cases[3], Err(AppError::BadRequest(_))));
        assert!(matches!(cases[4], Err(AppError::BadRequest(_))));
        assert!(matches!(cases[5], Err(AppError::BadRequest(_))));
        assert!(matches!(cases[6], Err(AppError::NotFound(_))));
    }

    #[test]
    fn alias_target_validation_rejects_a_cycle() {
        let served = alias_served();
        let aliases = HashMap::from([
            ("a".to_owned(), "b".to_owned()),
            ("b".to_owned(), "a".to_owned()),
        ]);

        let error = resolve_alias_target("a", "b", &aliases, &served).unwrap_err();

        assert!(matches!(error, AppError::BadRequest(message) if message.contains("cycle")));
    }

    #[tokio::test]
    async fn aliases_are_listed_without_persistence_as_empty() {
        let Json(body) = list_aliases(State(state_for(&[]))).await.unwrap();

        assert_eq!(body, json!({"persistent": false, "aliases": []}));
    }

    #[test]
    fn alias_changes_need_a_store() {
        let state = state_for(&[]);
        let served = alias_served();

        let created = create_alias_apply(&state, &alias_input("opus", "openai/gpt-4o"), &served);
        let updated = update_alias_apply(
            &state,
            "opus",
            &AliasUpdateInput {
                target: "openai/gpt-4o".into(),
            },
            &served,
        );
        let deleted = delete_alias_apply(&state, "opus");

        assert!(matches!(created, Err(AppError::BadRequest(_))));
        assert!(matches!(updated, Err(AppError::BadRequest(_))));
        assert!(matches!(deleted, Err(AppError::BadRequest(_))));
    }

    #[tokio::test]
    async fn alias_changes_pass_the_config_phases() {
        let (_dir, state) = persistent_state(
            "sqlite",
            &[
                ("LLM_HUB_PROFILES", "local"),
                ("LLM_HUB_LOCAL_BASE_URL", DEAD_BASE_URL),
                ("LLM_HUB_LOCAL_MODELS", "m"),
            ],
        );
        state.set_model_cache(
            json!({"object": "list", "data": [{"id": "local/m", "owned_by": "local"}]}),
        );
        let saved = gate_state(&state, vec![ConfigKind::AliasDeleted]);

        let Json(created) =
            create_alias(State(state.clone()), Json(alias_input("opus", "local/m")))
                .await
                .unwrap();
        let stopped = delete_alias(State(state.clone()), UrlPath("opus".into())).await;

        assert_eq!(created["target"], "local/m");
        assert!(matches!(
            stopped,
            Err(AppError::Rejected(StatusCode::FORBIDDEN, _))
        ));
        assert_eq!(
            *saved.lock().unwrap(),
            [(ConfigKind::AliasSaved, Some("opus".to_owned()))]
        );
        assert_eq!(state.resolve_alias("opus").as_deref(), Some("local/m"));
    }

    const INSIGHT_PROFILES: [(&str, &str); 5] = [
        ("LLM_HUB_PROFILES", "a,b,c"),
        ("LLM_HUB_A_BASE_URL", DEAD_BASE_URL),
        ("LLM_HUB_B_BASE_URL", DEAD_BASE_URL),
        ("LLM_HUB_C_BASE_URL", DEAD_BASE_URL),
        ("LLM_HUB_C_ENABLED", "false"),
    ];

    fn insights_state() -> (TempDir, AppState) {
        let (dir, state) = persistent_state("sqlite", &INSIGHT_PROFILES);
        state.set_model_cache(json!({"data": [
            {"id": "a/m1"},
            {"id": "b/m2"},
            {"id": "c/m3"},
        ]}));
        let calls: Vec<RequestOutcome> = (0..5).map(|_| outcome("a/m1", 200)).collect();
        record(&state, &calls);
        (dir, state)
    }

    fn model_ids(models: &Value) -> Vec<String> {
        let mut ids: Vec<String> = models
            .as_array()
            .unwrap()
            .iter()
            .map(|model| model["model"].as_str().unwrap().to_string())
            .collect();
        ids.sort();
        ids
    }

    #[tokio::test]
    async fn insights_list_enabled_catalog_models_beside_measured_ones() {
        let (_dir, state) = insights_state();

        let Json(body) = insights(State(state), Query(insights_query(Some("all"), None)))
            .await
            .unwrap();

        assert_eq!(body["range"], "all");
        assert_eq!(model_ids(&body["models"]), vec!["a/m1", "b/m2"]);
    }

    #[tokio::test]
    async fn insights_accept_each_window_and_reject_unknown_ones() {
        let (_dir, state) = insights_state();

        for range in ["1d", "7d", "30d"] {
            let Json(body) = insights(
                State(state.clone()),
                Query(insights_query(Some(range), None)),
            )
            .await
            .unwrap();
            assert_eq!(body["range"], range);
        }
        let unknown = insights(State(state), Query(insights_query(Some("90d"), None))).await;
        assert!(matches!(unknown, Err(AppError::BadRequest(_))));
    }

    #[tokio::test]
    async fn insights_pick_returns_the_ranked_model_or_not_found() {
        let (_dir, state) = insights_state();
        let mut strict = insights_query(None, None);
        strict.min_requests = Some(50);

        let Json(picked) = insights_pick(State(state.clone()), Query(insights_query(None, None)))
            .await
            .unwrap();
        let none = insights_pick(State(state), Query(strict)).await;

        assert_eq!(picked["model"], "a/m1");
        assert_eq!(picked["by"], "overall");
        assert!(matches!(none, Err(AppError::NotFound(_))));
    }

    #[tokio::test]
    async fn insights_agent_report_narrows_to_the_profile() {
        let (_dir, state) = insights_state();

        let Json(body) =
            insights_agent_report(State(state), Query(insights_query(None, Some(" b "))))
                .await
                .unwrap();

        assert_eq!(body["profile"], "b");
        assert_eq!(model_ids(&body["models"]), vec!["b/m2"]);
    }

    #[tokio::test]
    async fn analysis_models_recommend_the_ranked_model_within_the_fair_limit() {
        let (_dir, state) = insights_state();

        let Json(body) =
            insights_analysis_models(State(state), Query(insights_query(Some("all"), None)))
                .await
                .unwrap();

        assert_eq!(body["candidates"][0]["model"], "a/m1");
        assert_eq!(body["candidates"][0]["recommended"], true);
        assert!(body["estimated_input_tokens"].as_u64().unwrap() > 0);
        assert_eq!(
            body["max_output_tokens"],
            insights_analysis::ANALYSIS_MAX_OUTPUT_TOKENS
        );
    }

    async fn analysis_upstream(status: u16, reply: Value) -> (MockServer, TempDir, AppState) {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/chat/completions"))
            .respond_with(ResponseTemplate::new(status).set_body_json(reply))
            .mount(&server)
            .await;
        let base = server.uri();
        let (dir, state) = persistent_state(
            "sqlite",
            &[("LLM_HUB_PROFILES", "w"), ("LLM_HUB_W_BASE_URL", &base)],
        );
        (server, dir, state)
    }

    #[tokio::test]
    async fn analyze_returns_the_markdown_and_records_the_call() {
        let reply = json!({
            "choices": [{"message": {"role": "assistant", "content": "## At a glance\n- ok"}}],
            "usage": {"prompt_tokens": 900, "completion_tokens": 40}
        });
        let (server, _dir, state) = analysis_upstream(200, reply).await;

        let Json(body) = insights_analyze(
            State(state.clone()),
            Query(insights_query(Some("all"), None)),
            Json(InsightsAnalysisInput {
                model: "w/small".into(),
            }),
        )
        .await
        .unwrap();

        assert_eq!(body["model"], "w/small");
        assert_eq!(body["markdown"], "## At a glance\n- ok");
        let chats: Vec<_> = server
            .received_requests()
            .await
            .unwrap()
            .into_iter()
            .filter(|request| request.url.path() == "/chat/completions")
            .collect();
        assert_eq!(chats.len(), 1);
        let sent: Value = chats[0].body_json().unwrap();
        assert_eq!(sent["model"], "small");
        assert_eq!(sent["stream"], false);
        let logged = state
            .store()
            .unwrap()
            .filtered_outcomes(&StatsFilter {
                range_label: "all".into(),
                ..StatsFilter::default()
            })
            .unwrap();
        assert_eq!(
            logged[0].client.as_deref(),
            Some(insights_analysis::ANALYSIS_CLIENT)
        );
    }

    #[tokio::test]
    async fn analyze_explains_a_reply_that_spent_its_budget_thinking() {
        let reply = json!({"choices": [{"finish_reason": "length", "message": {"content": ""}}]});
        let (_server, _dir, state) = analysis_upstream(200, reply).await;

        let spent = insights_analyze(
            State(state),
            Query(insights_query(Some("all"), None)),
            Json(InsightsAnalysisInput {
                model: "w/small".into(),
            }),
        )
        .await;

        assert!(
            matches!(spent, Err(AppError::UpstreamUnavailable(reason)) if reason.contains("token budget"))
        );
    }

    #[tokio::test]
    async fn analyze_reports_a_failed_call_and_an_unknown_model() {
        let (_server, _dir, state) =
            analysis_upstream(500, json!({"error": {"message": "boom"}})).await;
        let run = |model: &str| {
            insights_analyze(
                State(state.clone()),
                Query(insights_query(Some("all"), None)),
                Json(InsightsAnalysisInput {
                    model: model.into(),
                }),
            )
        };

        let failed = run("w/small").await;
        let unknown = run("nope/small").await;
        let bare = run("small").await;

        assert!(
            matches!(failed, Err(AppError::UpstreamUnavailable(reason)) if reason.contains("HTTP 500"))
        );
        assert!(matches!(unknown, Err(AppError::BadRequest(_))));
        assert!(matches!(bare, Err(AppError::BadRequest(_))));
    }

    #[tokio::test]
    async fn insights_refresh_a_cold_model_list() {
        let (_dir, state) = persistent_state("sqlite", &[]);

        let Json(body) = insights(State(state.clone()), Query(insights_query(None, None)))
            .await
            .unwrap();

        assert_eq!(body["models"], json!([]));
        assert!(state.model_cache().is_some());
    }

    #[test]
    fn build_info_reports_sha_time_and_version() {
        let value = build_info_value("abc123", "1700000000000", "1.2.3");

        assert_eq!(value["git_sha"], "abc123");
        assert_eq!(value["built_at"], "2023-11-14T22:13:20.000Z");
        assert_eq!(value["version"], "1.2.3");
    }

    #[test]
    fn build_info_has_null_time_when_unset_or_invalid() {
        assert!(build_info_value("unknown", "0", "1")["built_at"].is_null());
        assert!(build_info_value("unknown", "x", "1")["built_at"].is_null());
    }

    #[tokio::test]
    async fn build_endpoint_returns_compiled_in_values() {
        let Json(value) = build_info().await;

        assert_eq!(value["git_sha"], crate::consts::GIT_SHA);
        assert_eq!(value["version"], VERSION);
    }
}
