use std::collections::{BTreeMap, HashMap, HashSet};
use utoipa::IntoParams;

use axum::Json;
use axum::extract::{Query, Request, State};
use axum::middleware::Next;
use axum::response::Response;
use futures_util::future::join_all;
use reqwest::StatusCode;
use reqwest::header::HeaderMap;
use serde::Deserialize;
use serde_json::{Value, json};

use crate::configs::{HubConfig, ProfileConfig};
use crate::consts::{CONTEXT_TOKENS_1M, MODELS_CACHE_TTL, MODELS_FANOUT_TIMEOUT};
use crate::dependencies::state::AppState;
use crate::routes::proxy::hub_policy;
use crate::schemas::error_body::ErrorBody;
use crate::schemas::hub_selector::HubSelector;
use crate::schemas::launch::profile_filter::ProfileFilter;
use crate::schemas::limit_evidence::LimitEvidence;
use crate::schemas::model_context::{advertised_models, max_input_tokens_from_item};
use crate::schemas::model_descriptor::ModelDescriptor;
use crate::schemas::model_descriptor_snapshot::ModelDescriptorSnapshot;
use crate::schemas::smart_auto_headers::SmartAutoHeaders;
use crate::schemas::smart_auto_policy::SmartAutoPolicy;
use crate::schemas::upstream_model::UpstreamModel;
use crate::services::copilot_auto::{
    AUTO_MODEL, AutoTier, CHAT_ENDPOINT, MESSAGES_ENDPOINT, RESPONSES_ENDPOINT,
};
use crate::services::copilot_prices::CopilotPrices;
use crate::services::data_policy::DataPolicy;
use crate::services::listed_prices;
use crate::services::model_descriptors::ModelDescriptors;
use crate::services::model_limits::ModelLimit;
use crate::services::smart_auto_pool::SmartAutoPool;
use crate::services::smart_auto_rules::LoadedRules;
use crate::services::upstream_auth;

pub(crate) const MODELS_PATH: &str = "/models";
/// The bare model id a Copilot profile advertises for Copilot Auto routing.
pub(crate) const COPILOT_AUTO_MODEL: &str = AUTO_MODEL;
const COPILOT_AUTO_ENDPOINTS: [&str; 3] = [CHAT_ENDPOINT, RESPONSES_ENDPOINT, MESSAGES_ENDPOINT];
/// The Smart Auto entry the model picker lists first and marks as recommended.
pub(crate) const RECOMMENDED_MODEL: &str = "hub/smart-auto-balance";
const COPILOT_POLICY_DISABLED: &str = "disabled";
const CLAUDE_ID_PREFIX: &str = "claude-";
const ANTHROPIC_VERSION_HEADER: &str = "anthropic-version";
/// Per-limit provenance object on each `/v1/models` entry.
const LIMITS_FIELD: &str = "llm_hub_limits";
/// Confidence is published to two decimals, so an `f32` like 0.6 does not print as 0.6000000238.
const CONFIDENCE_SCALE: f64 = 100.0;

/// `?profiles=a,b` limits a model list to those profiles, like the
/// `x-llm-hub-profiles` header.
#[derive(Debug, Deserialize, Default, IntoParams)]
#[into_params(parameter_in = Query)]
pub struct ProfilesQuery {
    pub profiles: Option<String>,
    /// `true` keeps the models a profile excludes, tagged `llm_hub_excluded`. Only `/v1/models` reads it.
    pub include_excluded: Option<bool>,
}

#[utoipa::path(get, path = "/v1/models", tag = "models", summary = "List models", params(ProfilesQuery), responses((status = 200, description = "Merged model list with <profile>/<model> ids. Local entries include an `engine` field: `llama` or `mistralrs`.", body = Object), (status = 401, description = "Missing or invalid hub key.", body = ErrorBody)))]
pub async fn list_models(
    State(state): State<AppState>,
    Query(query): Query<ProfilesQuery>,
    headers: HeaderMap,
) -> Json<Value> {
    let keep_excluded = query.include_excluded.unwrap_or(false);
    let mut payload = listed_models(&state, keep_excluded).await;
    if !keep_excluded {
        drop_out_of_quota(&mut payload, &state);
    }
    let filter = ProfileFilter::from_request(query.profiles.as_deref(), &headers);
    filter.retain_models(&mut payload);
    append_alias_entries(&mut payload, &state.aliases(), &filter);
    crate::services::model_picker::sort_models(&mut payload, &state);
    if headers.contains_key(ANTHROPIC_VERSION_HEADER) {
        add_anthropic_list_fields(&mut payload);
    }
    Json(payload)
}

/// Adds an entry for each alias whose target this payload serves, so the allowlist,
/// `exclude_models`, a disabled profile and quota cooling apply to the target only.
fn append_alias_entries(
    payload: &mut Value,
    aliases: &HashMap<String, String>,
    filter: &ProfileFilter,
) {
    let served = crate::services::aliases::served_ids(payload);
    let Some(models) = payload.get_mut("data").and_then(Value::as_array_mut) else {
        return;
    };
    let mut names: Vec<&String> = aliases.keys().collect();
    names.sort();
    for name in names {
        let target = &aliases[name];
        if !served.contains(target) || !filter.allows(target) {
            continue;
        }
        models.push(json!({
            "id": name,
            "object": "model",
            "owned_by": "alias",
            "display_name": format!("{name} → {target}"),
            "description": format!("Alias for {target}"),
            "llm_hub_alias": true,
            "llm_hub_alias_target": target,
        }));
    }
}

/// The cached model list, whatever its age, limited to enabled profiles.
/// The background loop keeps it fresh, so only an empty cache fans out.
pub async fn enabled_models(state: &AppState) -> Value {
    listed_models(state, false).await
}

/// `enabled_models` without the models a harness cannot use now because their quota is used up.
pub async fn available_models(state: &AppState) -> Value {
    let mut payload = enabled_models(state).await;
    drop_out_of_quota(&mut payload, state);
    payload
}

/// Drops the models of a profile the hub cooled (out of credits) and the models whose quota window
/// is used up for longer than a smoothing wait. A harness that lists them picks them and fails.
fn drop_out_of_quota(payload: &mut Value, state: &AppState) {
    let Some(models) = payload.get_mut("data").and_then(Value::as_array_mut) else {
        return;
    };
    let config = state.config();
    let (health, quota) = (state.model_health(), state.quota());
    let (instant, now_ms) = (std::time::Instant::now(), crate::services::store::now_ms());
    models.retain(|model| {
        let Some(owner) = model.get("owned_by").and_then(Value::as_str) else {
            return true;
        };
        if owner == HubSelector::NAMESPACE {
            return true;
        }
        if health.profile_cooled(owner, instant) {
            return false;
        }
        let id = model.get("id").and_then(Value::as_str).unwrap_or_default();
        let bare = id
            .strip_prefix(owner)
            .and_then(|rest| rest.strip_prefix('/'))
            .unwrap_or(id);
        let keys = config.profile(owner).map_or(1, |p| p.keys().len().max(1));
        !matches!(
            quota.verdict(owner, bare, keys, 1, now_ms),
            crate::services::quota::Verdict::Skip {
                until_ms: Some(_),
                ..
            }
        )
    });
}

/// `enabled_models`, optionally keeping the models a profile excludes with `llm_hub_excluded: true`.
pub(crate) async fn listed_models(state: &AppState, keep_excluded: bool) -> Value {
    let mut payload = match state.model_cache() {
        Some(cached) => cached.payload.clone(),
        None => refresh_models(state).await,
    };
    let config = state.config();
    filter_models(&mut payload, &config.profiles, keep_excluded);
    payload
}

/// Anthropic SDK clients read a model list as `{data, has_more, first_id, last_id}`
/// with `type: "model"` items. The `object` and `owned_by` fields stay for other clients.
fn add_anthropic_list_fields(payload: &mut Value) {
    let Some(obj) = payload.as_object_mut() else {
        return;
    };
    let mut first_id = Value::Null;
    let mut last_id = Value::Null;
    if let Some(models) = obj.get_mut("data").and_then(Value::as_array_mut) {
        for model in models.iter_mut() {
            if let Some(model) = model.as_object_mut() {
                model.entry("type").or_insert_with(|| json!("model"));
            }
        }
        first_id = models.first().map_or(Value::Null, |m| m["id"].clone());
        last_id = models.last().map_or(Value::Null, |m| m["id"].clone());
    }
    obj.insert("has_more".into(), json!(false));
    obj.insert("first_id".into(), first_id);
    obj.insert("last_id".into(), last_id);
}

/// Refreshes only `profile`'s listing and splices it into the cached payload, so one profile's
/// recheck neither calls the other upstreams nor changes their entries.
pub async fn refresh_profile_models(state: &AppState, profile: &ProfileConfig) {
    let result = if state.managed().is_stopped(profile).await {
        None
    } else {
        Some(fetch_profile_models(state, profile).await)
    };
    let listing = listing_or_fallback(state, profile, result);
    let Some(cached) = state.model_cache() else {
        refresh_models(state).await;
        return;
    };
    let mut payload = cached.payload.clone();
    let mut fresh = listing.models;
    crate::services::effort_levels::EffortLevels::fill_missing(&mut fresh);
    if crate::services::pricing::annotate_listing(&mut fresh, &state.pricing_book()) {
        state.copilot_prices().request_refresh();
    }
    if profile.copilot.is_some() {
        let only: HashSet<&str> = HashSet::from([profile.name.as_str()]);
        annotate_copilot_descriptions(&mut fresh, &only, &state.copilot_descriptions().snapshot());
    }
    if let Some(data) = payload.get_mut("data").and_then(Value::as_array_mut) {
        let owner =
            |m: &Value| m.get("owned_by").and_then(Value::as_str) == Some(profile.name.as_str());
        let at = data.iter().position(owner).unwrap_or(data.len());
        data.retain(|m| !owner(m));
        let at = at.min(data.len());
        data.splice(at..at, fresh);
    }
    let mut descriptors: Vec<ModelDescriptor> = state
        .all_model_descriptors()
        .iter()
        .filter(|d| d.profile != profile.name)
        .cloned()
        .collect();
    descriptors.extend(listing.descriptors);
    state.set_model_descriptors(descriptors);
    state.set_model_cache(payload);
}

/// Records the upstream health for one profile's fetch and returns its listing, or the fallback.
fn listing_or_fallback(
    state: &AppState,
    profile: &ProfileConfig,
    result: Option<Result<ProfileListing, String>>,
) -> ProfileListing {
    match result {
        None => {
            state.set_upstream_idle(&profile.name);
            fallback_models(state, profile)
        }
        Some(Ok(listing)) => {
            state.set_upstream_health(&profile.name, true, "models refresh succeeded");
            listing
        }
        Some(Err(reason)) if lists_no_models(profile, &reason) => {
            state.set_upstream_health(&profile.name, true, "provider has no model listing");
            fallback_models(state, profile)
        }
        Some(Err(reason)) => {
            state.set_upstream_health(&profile.name, false, &reason);
            tracing::warn!(profile = %profile.name, "models fetch failed: {reason}");
            fallback_models(state, profile)
        }
    }
}

/// Fans out to every enabled upstream, rewrites ids to `<profile>/<id>`,
/// merges. A dead upstream contributes nothing (or its static list) and a
/// warning — never a 502.
pub async fn refresh_models(state: &AppState) -> Value {
    let config = state.config();
    let enabled: Vec<&ProfileConfig> = config.profiles.iter().filter(|p| p.enabled).collect();

    let fetches = enabled.iter().map(|profile| async move {
        if state.managed().is_stopped(profile).await {
            return None;
        }
        Some(fetch_profile_models(state, profile).await)
    });
    let per_profile = join_all(fetches).await;

    let mut merged = Vec::new();
    let mut descriptors = Vec::new();
    for (profile, result) in enabled.iter().zip(per_profile) {
        let listing = listing_or_fallback(state, profile, result);
        merged.extend(listing.models);
        descriptors.extend(listing.descriptors);
    }

    state.set_model_descriptors(descriptors);
    crate::services::effort_levels::EffortLevels::fill_missing(&mut merged);
    if crate::services::pricing::annotate_listing(&mut merged, &state.pricing_book()) {
        state.copilot_prices().request_refresh();
    }
    let copilot_profiles: HashSet<&str> = config
        .profiles
        .iter()
        .filter(|p| p.enabled && p.copilot.is_some())
        .map(|p| p.name.as_str())
        .collect();
    annotate_copilot_descriptions(
        &mut merged,
        &copilot_profiles,
        &state.copilot_descriptions().snapshot(),
    );
    let rules = state.smart_auto_rules().current();
    merged.extend(smart_auto_entries(
        &state.config(),
        &state.smart_auto_descriptors(rules.rules.use_profile_filters),
        &rules,
    ));
    merged.extend(free_entries(&state.config()));
    let payload = json!({ "object": "list", "data": merged });
    state.set_model_cache(payload.clone());
    payload
}

/// True when the upstream has no `GET /models` (404 or 405, as Cloudflare Workers AI answers) and
/// the profile names its models, so the missing listing is not an outage.
fn lists_no_models(profile: &ProfileConfig, reason: &str) -> bool {
    let unsupported = [StatusCode::NOT_FOUND, StatusCode::METHOD_NOT_ALLOWED];
    !profile.static_models.is_empty()
        && unsupported
            .iter()
            .any(|status| reason == format!("status {status}"))
}

/// Replaces the `via llm-hub profile` text of a Copilot model that has a GitHub Docs row.
/// The Smart Auto tiers keep their own description, and a model without a row keeps its text.
fn annotate_copilot_descriptions(
    models: &mut [Value],
    copilot_profiles: &HashSet<&str>,
    table: &HashMap<String, String>,
) {
    for model in models {
        let Some(id) = model.get("id").and_then(Value::as_str) else {
            continue;
        };
        let Some((profile, bare)) = id.split_once('/') else {
            continue;
        };
        if !copilot_profiles.contains(profile) || AutoTier::from_model(bare).is_some() {
            continue;
        }
        let Some(text) = table.get(&CopilotPrices::normalize_id(bare)) else {
            continue;
        };
        if let Some(obj) = model.as_object_mut() {
            obj.insert("description".into(), json!(text));
        }
    }
}

/// One profile's advertised `/v1/models` entries and the descriptors of its concrete models.
struct ProfileListing {
    models: Vec<Value>,
    descriptors: Vec<ModelDescriptor>,
}

async fn fetch_profile_models(
    state: &AppState,
    profile: &ProfileConfig,
) -> Result<ProfileListing, String> {
    if profile.peer.is_some() {
        return fetch_peer_models(state, profile).await;
    }
    if profile.local.is_some() {
        return Ok(local_models(state, profile));
    }
    state.managed().ensure_resident(profile).await?;
    let client = state.client(&profile.name).ok_or("no client for profile")?;
    let body = tokio::time::timeout(
        MODELS_FANOUT_TIMEOUT,
        fetch_models_body(state, &client, profile),
    )
    .await
    .map_err(|_| "timeout".to_string())??;
    let items = body
        .get("data")
        .and_then(Value::as_array)
        .ok_or("no data array in /models response")?;

    let usable: Vec<&Value> = items
        .iter()
        .filter(|item| profile.copilot.is_none() || is_copilot_model_usable(item))
        .collect();
    if profile.copilot.is_none() {
        state
            .listed_prices()
            .replace_profile(&profile.name, &listed_prices::from_listing(&usable));
        let named = unlisted_named_models(profile, &usable);
        let usable: Vec<&Value> = usable.iter().copied().chain(named.iter()).collect();
        return Ok(describe_and_rewrite(profile, &usable, None));
    }
    state.update_copilot_catalog(
        &profile.name,
        usable.iter().copied().cloned().collect(),
        upstream_catalog(profile, &usable),
    );
    Ok(copilot_models(state, profile, &usable))
}

/// The named models of a profile whose listing holds none of them, as Z.ai omits its free Flash
/// ids from `/models`. A listing that holds any named model is trusted, so retired ids stay out.
fn unlisted_named_models(profile: &ProfileConfig, listed: &[&Value]) -> Vec<Value> {
    let any_listed = listed
        .iter()
        .filter_map(|item| item.get("id").and_then(Value::as_str))
        .any(|id| !profile.excludes_model(id));
    if !profile.has_model_allowlist() || any_listed {
        return Vec::new();
    }
    profile
        .static_models
        .iter()
        .filter(|id| !id.contains('*'))
        .map(|id| json!({ "id": id }))
        .collect()
}

async fn fetch_peer_models(
    state: &AppState,
    profile: &ProfileConfig,
) -> Result<ProfileListing, String> {
    let client = state
        .client(&profile.name)
        .ok_or("no client for peer profile")?;
    let snapshot = crate::services::peer::probe(&client, profile).await;
    let reachable = snapshot.reachable;
    let message = snapshot.message.clone();
    state.set_peer_snapshot(&profile.name, snapshot.clone());
    if !reachable {
        return Err(message);
    }
    let items: Vec<Value> = snapshot
        .models
        .iter()
        .map(|id| serde_json::json!({ "id": id }))
        .collect();
    let items: Vec<&Value> = items.iter().collect();
    Ok(describe_and_rewrite(profile, &items, None))
}

/// The registry rows of a `KIND=local` profile, each with its context size. Listing them reads
/// the pool's in-memory rows, so it neither calls a model process nor starts one.
fn local_models(state: &AppState, profile: &ProfileConfig) -> ProfileListing {
    let rows = state.local_pool().rows(&profile.name).unwrap_or_default();
    let items: Vec<Value> = rows
        .iter()
        .map(|row| {
            json!({
                "id": row.id,
                "object": "model",
                "context_length": row.ctx,
                "engine": row.engine.as_str()
            })
        })
        .collect();
    let items: Vec<&Value> = items.iter().collect();
    describe_and_rewrite(profile, &items, None)
}

/// A failed fetch lists the profile's last Copilot catalog, so a restart with
/// a slow upstream does not cache an empty list. Other profiles list their
/// static models.
fn fallback_models(state: &AppState, profile: &ProfileConfig) -> ProfileListing {
    let catalog = state.copilot_catalog(&profile.name);
    if profile.copilot.is_none() || catalog.is_empty() {
        let items: Vec<Value> = profile
            .static_models
            .iter()
            .map(|id| json!({ "id": id }))
            .collect();
        let items: Vec<&Value> = items.iter().collect();
        return ProfileListing {
            models: static_models(profile),
            descriptors: ModelDescriptors::build(profile, &items, None),
        };
    }
    let items: Vec<&Value> = catalog.iter().collect();
    copilot_models(state, profile, &items)
}

/// Upstream entries that are real models, not Copilot's own Auto selectors.
fn concrete_copilot_items<'a>(items: &[&'a Value]) -> Vec<&'a Value> {
    items
        .iter()
        .copied()
        .filter(|item| {
            item.get("id")
                .and_then(Value::as_str)
                .and_then(AutoTier::from_model)
                .is_none()
        })
        .collect()
}

/// The learned and seeded limits are read here, so a limit learned since the last
/// refresh reaches both the advertised window and the descriptor.
fn concrete_copilot_listing(
    state: &AppState,
    profile: &ProfileConfig,
    items: &[&Value],
) -> ProfileListing {
    let limits = state.model_limits().for_profile(&profile.name);
    describe_and_rewrite(profile, &concrete_copilot_items(items), Some(&limits))
}

/// Describes each entry and rewrites it with that descriptor in one pass.
fn describe_and_rewrite(
    profile: &ProfileConfig,
    items: &[&Value],
    limits: Option<&HashMap<String, ModelLimit>>,
) -> ProfileListing {
    let mut models = Vec::with_capacity(items.len());
    let mut descriptors = Vec::with_capacity(items.len());
    for item in items {
        let descriptor = ModelDescriptors::describe(profile, item, limits);
        models.extend(rewrite_model(profile, item, limits, descriptor.as_ref()));
        descriptors.extend(descriptor);
    }
    ProfileListing {
        models,
        descriptors,
    }
}

fn copilot_models(state: &AppState, profile: &ProfileConfig, items: &[&Value]) -> ProfileListing {
    let ProfileListing {
        mut models,
        descriptors,
    } = concrete_copilot_listing(state, profile, items);
    for tier in AutoTier::ALL {
        let id = if tier == AutoTier::default() {
            COPILOT_AUTO_MODEL.to_string()
        } else {
            tier.model_id()
        };
        models.push(copilot_auto_model(profile, &id, tier));
    }
    ProfileListing {
        models,
        descriptors,
    }
}

/// Loads the Copilot catalogs saved by earlier runs, so the first request after
/// a restart already maps dashed Claude ids and picks native `/v1/messages`.
pub fn restore_catalogs(state: &AppState) {
    let Some(store) = state.store() else {
        return;
    };
    let mut stored = match store.load_model_catalogs() {
        Ok(stored) => stored,
        Err(e) => {
            tracing::warn!("cannot load the saved model catalogs: {e}");
            return;
        }
    };
    let config = state.config();
    let mut descriptors = Vec::new();
    for profile in config.profiles.iter().filter(|p| p.copilot.is_some()) {
        let Some(entries) = stored.remove(&profile.name) else {
            continue;
        };
        let items: Vec<&Value> = entries.iter().collect();
        state.set_upstream_models(&profile.name, upstream_catalog(profile, &items));
        if profile.enabled {
            descriptors.extend(concrete_copilot_listing(state, profile, &items).descriptors);
        }
        state.set_copilot_catalog(&profile.name, entries);
    }
    state.set_model_descriptors(descriptors);
}

/// Holds a proxied request until the first fan-out maps Copilot ids, when a
/// Copilot profile has no catalog yet.
pub async fn await_first_catalog(
    State(state): State<AppState>,
    request: Request,
    next: Next,
) -> Response {
    if !state.first_refresh().initialized() && lacks_copilot_catalog(&state) {
        let wait = tokio::time::timeout(MODELS_FANOUT_TIMEOUT, first_refresh(&state));
        if wait.await.is_err() {
            tracing::warn!("first model refresh is still running, sending the request anyway");
        }
    }
    next.run(request).await
}

fn lacks_copilot_catalog(state: &AppState) -> bool {
    state
        .config()
        .profiles
        .iter()
        .any(|p| p.enabled && p.copilot.is_some() && !state.has_upstream_models(&p.name))
}

/// The first fan-out since startup. Concurrent callers share one run.
async fn first_refresh(state: &AppState) {
    state
        .first_refresh()
        .get_or_init(|| async {
            refresh_models(state).await;
        })
        .await;
}

/// Runs the first fan-out before a successor listens, so its first requests answer from the
/// model cache. After `limit` it returns and the fan-out goes on in the background.
pub async fn warm_up(state: &AppState, limit: std::time::Duration) {
    if tokio::time::timeout(limit, first_refresh(state))
        .await
        .is_err()
    {
        tracing::warn!("the first model refresh is still running; listening anyway");
    }
}

fn copilot_auto_model(profile: &ProfileConfig, bare_id: &str, tier: AutoTier) -> Value {
    json!({
        "id": format!("{}/{bare_id}", profile.name),
        "object": "model",
        "type": "model",
        "owned_by": profile.name,
        "display_name": format!("Auto ({}) · {}", tier.label(), profile.label()),
        "description": tier.description(),
        "auto_tier": tier.as_str(),
        "supported_endpoints": COPILOT_AUTO_ENDPOINTS,
    })
}

/// Advertised bare id → the id upstream expects and whether it speaks `/v1/messages`.
fn upstream_catalog(profile: &ProfileConfig, items: &[&Value]) -> HashMap<String, UpstreamModel> {
    items
        .iter()
        .filter_map(|item| {
            let upstream_id = item.get("id").and_then(Value::as_str)?;
            let native_messages = item
                .get("supported_endpoints")
                .and_then(Value::as_array)
                .is_some_and(|endpoints| {
                    endpoints
                        .iter()
                        .any(|e| e.as_str() == Some(MESSAGES_ENDPOINT))
                });
            let entry = UpstreamModel {
                upstream_id: upstream_id.to_string(),
                native_messages,
            };
            Some((advertised_bare_id(profile, upstream_id), entry))
        })
        .collect()
}

/// Copilot lists Claude ids dotted (`claude-opus-4.5`); Claude Code recognises
/// only the dashed Anthropic form (`claude-opus-4-5`).
pub(crate) fn advertised_bare_id(profile: &ProfileConfig, raw_id: &str) -> String {
    if profile.copilot.is_none() || !raw_id.starts_with(CLAUDE_ID_PREFIX) {
        return raw_id.to_string();
    }
    let chars: Vec<char> = raw_id.chars().collect();
    chars
        .iter()
        .enumerate()
        .map(|(i, &c)| {
            let between_digits = i > 0
                && chars[i - 1].is_ascii_digit()
                && chars.get(i + 1).is_some_and(char::is_ascii_digit);
            if c == '.' && between_digits { '-' } else { c }
        })
        .collect()
}

async fn fetch_models_body(
    state: &AppState,
    client: &reqwest::Client,
    profile: &ProfileConfig,
) -> Result<Value, String> {
    let response = send_models_request(state, client, profile).await?;
    let status = response.status();
    if !status.is_success() {
        return Err(format!("status {status}"));
    }
    response.json().await.map_err(|e| e.to_string())
}

/// Sends the profile's authenticated `GET /models` and drops a Copilot session the upstream rejects.
pub(crate) async fn send_models_request(
    state: &AppState,
    client: &reqwest::Client,
    profile: &ProfileConfig,
) -> Result<reqwest::Response, String> {
    let mut headers = HeaderMap::new();
    let (base, copilot_bearer) =
        upstream_auth::resolve(state, client, profile, MODELS_PATH, &[], &mut headers).await?;
    let mut request = client.get(format!("{base}{MODELS_PATH}")).headers(headers);
    for (name, value) in &profile.extra_headers {
        request = request.header(name, value);
    }
    let response = request.send().await.map_err(|e| e.to_string())?;
    upstream_auth::invalidate_if_unauthorized(
        state,
        &profile.name,
        response.status(),
        copilot_bearer.as_deref(),
    )
    .await;
    Ok(response)
}

/// Copilot lists models its own clients hide or the account's policy disables.
fn is_copilot_model_usable(item: &Value) -> bool {
    let picker_disabled = item.get("model_picker_enabled").and_then(Value::as_bool) == Some(false);
    let policy_disabled =
        item.pointer("/policy/state").and_then(Value::as_str) == Some(COPILOT_POLICY_DISABLED);
    !picker_disabled && !policy_disabled
}

/// `limits` holds a Copilot profile's learned and seeded prompt limits; see
/// [`advertised_prompt_limit`] for which source wins. Returns one entry, or two for a 1M model.
fn rewrite_model(
    profile: &ProfileConfig,
    item: &Value,
    limits: Option<&HashMap<String, ModelLimit>>,
    descriptor: Option<&ModelDescriptor>,
) -> Vec<Value> {
    let raw_id = item.get("id").and_then(Value::as_str).unwrap_or_default();
    let upstream_tokens = advertised_prompt_limit(raw_id, item, limits);
    let bare = advertised_bare_id(profile, raw_id);
    let qualified = format!("{}/{}", profile.name, bare);
    advertised_models(&qualified, upstream_tokens)
        .into_iter()
        .map(|(advertised, tokens)| {
            let mut model = item.clone();
            if let Some(obj) = model.as_object_mut() {
                obj.insert("id".into(), json!(advertised));
                obj.insert("owned_by".into(), json!(profile.name));
                annotate_labels(obj, profile, &bare);
                annotate_context(obj, tokens);
                if let Some(descriptor) = descriptor {
                    annotate_limits(obj, descriptor);
                }
            }
            model
        })
        .collect()
}

/// Prompt limit to advertise: learned from a Copilot rejection, then the measured seed, then the
/// listed `/models` value as a fallback, because Copilot `/models` understates most models.
fn advertised_prompt_limit(
    raw_id: &str,
    item: &Value,
    limits: Option<&HashMap<String, ModelLimit>>,
) -> Option<u64> {
    limits
        .and_then(|limits| limits.get(raw_id))
        .map(|known| known.limit)
        .or_else(|| max_input_tokens_from_item(item))
}

fn static_models(profile: &ProfileConfig) -> Vec<Value> {
    profile
        .static_models
        .iter()
        .flat_map(|id| {
            let qualified = format!("{}/{}", profile.name, id);
            advertised_models(&qualified, None)
                .into_iter()
                .map(move |(advertised, tokens)| {
                    let mut model = json!({
                        "id": advertised,
                        "object": "model",
                        "owned_by": profile.name,
                    });
                    if let Some(obj) = model.as_object_mut() {
                        annotate_labels(obj, profile, id);
                        annotate_context(obj, tokens);
                    }
                    model
                })
        })
        .collect()
}

/// Drops the models of disabled or unknown profiles. A model its profile excludes is dropped too,
/// or kept with `llm_hub_excluded: true` when `keep_excluded` is set.
fn filter_models(payload: &mut Value, profiles: &[ProfileConfig], keep_excluded: bool) {
    let Some(models) = payload.get_mut("data").and_then(Value::as_array_mut) else {
        return;
    };

    models.retain_mut(|model| {
        let Some(owner) = model.get("owned_by").and_then(Value::as_str) else {
            return false;
        };
        if owner == HubSelector::NAMESPACE {
            return true;
        }
        let Some(profile) = profiles
            .iter()
            .find(|profile| profile.enabled && profile.name == owner)
        else {
            return false;
        };
        let id = model.get("id").and_then(Value::as_str).unwrap_or_default();
        let bare = id
            .strip_prefix(owner)
            .and_then(|rest| rest.strip_prefix('/'))
            .unwrap_or(id);
        if !profile.excludes_model(bare) {
            return true;
        }
        if !keep_excluded {
            return false;
        }
        if let Some(entry) = model.as_object_mut() {
            entry.insert("llm_hub_excluded".into(), json!(true));
        }
        true
    });
}

/// Claude Code's picker shows `display_name` when it differs from the id.
fn annotate_labels(obj: &mut serde_json::Map<String, Value>, profile: &ProfileConfig, bare: &str) {
    let label = profile.label();
    obj.insert("display_name".into(), json!(format!("{bare} · {label}")));
    obj.insert(
        "description".into(),
        json!(format!("via llm-hub profile {label}")),
    );
}

fn annotate_context(obj: &mut serde_json::Map<String, Value>, tokens: Option<u64>) {
    let Some(tokens) = tokens else {
        return;
    };
    obj.insert("max_input_tokens".into(), json!(tokens));
    obj.insert("context_length".into(), json!(tokens));
    obj.insert("context_window".into(), json!(tokens));
}

/// Adds `max_output_tokens` when the output limit is known, and `llm_hub_limits` with the
/// provenance of each known limit. Unknown limits are left out rather than written as null.
fn annotate_limits(obj: &mut serde_json::Map<String, Value>, descriptor: &ModelDescriptor) {
    if let Some(output) = &descriptor.output {
        obj.insert("max_output_tokens".into(), json!(output.value));
    }
    let provenance: serde_json::Map<String, Value> = [
        ("input", &descriptor.input),
        ("context", &descriptor.context),
        ("output", &descriptor.output),
        ("runtime_context", &descriptor.runtime_context),
    ]
    .into_iter()
    .filter_map(|(name, evidence)| Some((name.to_string(), limit_provenance(evidence.as_ref()?))))
    .collect();
    if !provenance.is_empty() {
        obj.insert(LIMITS_FIELD.into(), Value::Object(provenance));
    }
}

fn limit_provenance(evidence: &LimitEvidence) -> Value {
    let confidence = (f64::from(evidence.confidence) * CONFIDENCE_SCALE).round() / CONFIDENCE_SCALE;
    let mut entry = json!({
        "value": evidence.value,
        "source": evidence.source,
        "confidence": confidence,
        "conflict": evidence.conflict,
    });
    if let Some(observed_at) = evidence.observed_at {
        entry["observed_at"] = json!(observed_at);
    }
    entry
}

fn free_entries(config: &HubConfig) -> Vec<Value> {
    [
        ("free/auto", "Free Auto", DataPolicy::MayTrain),
        ("free/private", "Free Private", DataPolicy::NoTrain),
    ]
    .into_iter()
    .filter(|(_, _, required)| {
        config.profiles.iter().any(|profile| {
            profile.enabled
                && profile.provider.is_some()
                && (*required == DataPolicy::MayTrain || profile.data_policy == DataPolicy::NoTrain)
        })
    })
    .map(|(id, label, policy)| {
        json!({
            "id": id,
            "object": "model",
            "owned_by": "free",
            "display_name": label,
            "data_policy": policy.as_str(),
            "description": "Free provider group · via llm-hub"
        })
    })
    .collect()
}

/// The virtual `hub/*` Smart Auto entries, each limited to the pool the active rules let it pick from.
fn smart_auto_entries(
    config: &HubConfig,
    snapshot: &ModelDescriptorSnapshot,
    rules: &LoadedRules,
) -> Vec<Value> {
    HubSelector::builtin_names()
        .into_iter()
        .filter_map(|name| {
            let id = format!("{}/{name}", HubSelector::NAMESPACE);
            let selector = HubSelector::parse(&id, &BTreeMap::new()).ok()??;
            let policy = hub_policy(config, rules, &selector, &SmartAutoHeaders::default());
            let pool = eligible_pool(snapshot, &policy);
            Some(smart_auto_entry(&id, &selector, &pool))
        })
        .collect()
}

/// The concrete models any client route could pick for this policy, sorted by qualified id.
fn eligible_pool<'a>(
    snapshot: &'a ModelDescriptorSnapshot,
    policy: &SmartAutoPolicy,
) -> Vec<&'a ModelDescriptor> {
    let mut pool: BTreeMap<&str, &ModelDescriptor> = BTreeMap::new();
    for endpoint in COPILOT_AUTO_ENDPOINTS {
        for descriptor in SmartAutoPool::eligible(snapshot, policy, endpoint, 0) {
            pool.entry(descriptor.qualified_id.as_str())
                .or_insert(descriptor);
        }
    }
    pool.into_values().collect()
}

/// One Smart Auto entry. Its limits are the smallest the pool guarantees, and unknown ones are left out.
fn smart_auto_entry(id: &str, selector: &HubSelector, pool: &[&ModelDescriptor]) -> Value {
    let tier = AutoTier::from(selector.tier).label();
    let mut entry = json!({
        "id": id,
        "object": "model",
        "owned_by": HubSelector::NAMESPACE,
        "display_name": smart_auto_label(selector),
        "description": format!("Smart Auto {tier} tier · via llm-hub"),
        "recommended": id == RECOMMENDED_MODEL,
        "capabilities": {"supports": {"vision": pool_has_vision(pool)}},
    });
    let limits = SmartAutoPool::advertised_limits(pool);
    if let Some(obj) = entry.as_object_mut() {
        if let Some(input) = limits.input {
            obj.insert("max_input_tokens".into(), json!(input));
        }
        if let Some(context) = limits.context {
            obj.insert("context_length".into(), json!(context));
            obj.insert("context_window".into(), json!(context));
        }
        if let Some(output) = limits.output {
            obj.insert("max_output_tokens".into(), json!(output));
        }
    }
    entry
}

/// Whether at least one model in the pool reads images, so Smart Auto advertises vision when it
/// can route an image request to one of them.
fn pool_has_vision(pool: &[&ModelDescriptor]) -> bool {
    pool.iter()
        .any(|descriptor| descriptor.vision == Some(true))
}

/// The picker name: the tier, then the one-million minimum a built-in preset adds.
fn smart_auto_label(selector: &HubSelector) -> String {
    let tier = AutoTier::from(selector.tier).label();
    let policy = &selector.policy;
    let minimum = if policy.min_input_tokens == Some(CONTEXT_TOKENS_1M) {
        ", 1M input"
    } else if policy.min_context_tokens == Some(CONTEXT_TOKENS_1M) {
        ", 1M context"
    } else {
        ""
    };
    format!("Smart Auto ({tier}{minimum})")
}

/// Spawned from main: keeps the cache warm so client startups never fan out.
pub fn spawn_background_refresh(state: AppState) {
    tokio::spawn(async move {
        crate::services::model_picker::refresh_usage(&state).await;
        first_refresh(&state).await;
        loop {
            tokio::time::sleep(MODELS_CACHE_TTL).await;
            crate::services::model_picker::refresh_usage(&state).await;
            refresh_models(&state).await;
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::configs::{CopilotFlow, HubConfig, ProfileConfig, TokenRates};
    use crate::consts::CONTEXT_TOKENS_1M;
    use crate::schemas::evidence_source::EvidenceSource;
    use crate::schemas::limit_evidence::LimitEvidence;
    use crate::schemas::model_context::LISTED_CONFIDENCE;
    use crate::services::fake_gh_cli::FakeGhCli;
    use crate::services::gh_cli::GhOutcome;
    use crate::services::memory_credential_store::MemoryCredentialStore;
    use crate::services::store::Store;
    use std::collections::HashMap;
    use std::sync::Arc;
    use std::time::Duration;
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    const DEAD_BASE_URL: &str = "http://127.0.0.1:9";

    fn state_from(vars: &[(&str, &str)]) -> AppState {
        state_with_store(vars, None)
    }

    fn state_with_store(vars: &[(&str, &str)], store: Option<Store>) -> AppState {
        let vars: HashMap<String, String> = vars
            .iter()
            .map(|(key, value)| ((*key).to_string(), (*value).to_string()))
            .collect();
        AppState::with_seams(
            HubConfig::from_map(&vars).unwrap(),
            store,
            Arc::new(MemoryCredentialStore::default()),
            Arc::new(FakeGhCli::new(GhOutcome::Token("gho_test".to_string()))),
        )
        .unwrap()
    }

    fn copilot_state(github_api_url: &str) -> AppState {
        copilot_state_with_store(github_api_url, None)
    }

    fn copilot_state_with_store(github_api_url: &str, store: Option<Store>) -> AppState {
        state_with_store(
            &[
                ("LLM_HUB_PROFILES", "copilot"),
                ("LLM_HUB_COPILOT_BASE_URL", DEAD_BASE_URL),
                ("LLM_HUB_COPILOT_AUTH", CopilotFlow::Opencode.auth_value()),
                ("LLM_HUB_COPILOT_GITHUB_API_URL", github_api_url),
            ],
            store,
        )
    }

    fn sqlite_store(path: &std::path::Path) -> Store {
        Store::open("sqlite", Some(path.to_str().unwrap())).unwrap()
    }

    /// A GitHub API and a Copilot API whose `/models` lists `models`, served
    /// after `delay`, at most `expected` times when given.
    async fn copilot_upstream(
        models: Value,
        delay: Duration,
        expected: Option<u64>,
    ) -> (MockServer, MockServer) {
        let github = MockServer::start().await;
        let copilot = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/copilot_internal/user"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "chat_enabled": true,
                "endpoints": {"api": copilot.uri()},
            })))
            .mount(&github)
            .await;
        mount_models(&copilot, models, delay, expected).await;
        (github, copilot)
    }

    async fn mount_models(
        copilot: &MockServer,
        models: Value,
        delay: Duration,
        expected: Option<u64>,
    ) {
        let mock = Mock::given(method("GET"))
            .and(path(MODELS_PATH))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_json(json!({ "data": models }))
                    .set_delay(delay),
            );
        match expected {
            Some(times) => mock.expect(times).mount(copilot).await,
            None => mock.mount(copilot).await,
        }
    }

    fn opus_catalog() -> Value {
        json!([{"id": "claude-opus-5.5", "supported_endpoints": ["/v1/messages"]}])
    }

    fn stored_ids(state: &AppState) -> Vec<String> {
        state.store().unwrap().load_model_catalogs().unwrap()["copilot"]
            .iter()
            .filter_map(|entry| entry["id"].as_str().map(str::to_string))
            .collect()
    }

    /// Serves a route behind [`await_first_catalog`] that answers with the
    /// upstream id `claude-opus-5-5` maps to when the handler runs.
    async fn serve_mapping_probe(state: AppState) -> String {
        async fn probe(State(state): State<AppState>) -> String {
            state
                .upstream_model("copilot", "claude-opus-5-5")
                .map_or_else(|| "unmapped".to_string(), |m| m.upstream_id)
        }
        let router = axum::Router::new()
            .route("/probe", axum::routing::post(probe))
            .route_layer(axum::middleware::from_fn_with_state(
                state.clone(),
                await_first_catalog,
            ))
            .with_state(state);
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}/probe", listener.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(listener, router).await });
        base
    }

    async fn models_listing_answering(status: u16) -> MockServer {
        let upstream = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/models"))
            .respond_with(ResponseTemplate::new(status))
            .mount(&upstream)
            .await;
        upstream
    }

    fn named_models_state(base: &str, models: &str) -> AppState {
        state_from(&[
            ("LLM_HUB_PROFILES", "cf"),
            ("LLM_HUB_CF_BASE_URL", base),
            ("LLM_HUB_CF_API_KEY", "k"),
            ("LLM_HUB_CF_MODELS", models),
        ])
    }

    #[tokio::test]
    async fn no_models_endpoint_with_named_models_is_healthy_and_lists_them() {
        let upstream = models_listing_answering(405).await;
        let state = named_models_state(&upstream.uri(), "@cf/meta/llama-3.2-3b-instruct");

        let payload = refresh_models(&state).await;

        assert!(state.upstream_health()["cf"]);
        let ids: Vec<&str> = payload["data"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|m| m["id"].as_str())
            .collect();
        assert!(ids.contains(&"cf/@cf/meta/llama-3.2-3b-instruct"));
    }

    #[tokio::test]
    async fn no_models_endpoint_without_named_models_stays_unhealthy() {
        let upstream = models_listing_answering(405).await;
        let state = named_models_state(&upstream.uri(), "");

        refresh_models(&state).await;

        assert!(!state.upstream_health()["cf"]);
    }

    #[tokio::test]
    async fn a_server_error_with_named_models_stays_unhealthy() {
        let upstream = models_listing_answering(500).await;
        let state = named_models_state(&upstream.uri(), "m");

        refresh_models(&state).await;

        assert!(!state.upstream_health()["cf"]);
    }

    #[tokio::test]
    async fn stopped_managed_profile_is_idle_with_its_static_models() {
        let state = state_from(&[
            ("LLM_HUB_PROFILES", "whisper"),
            ("LLM_HUB_WHISPER_BASE_URL", "http://127.0.0.1:9/v1"),
            ("LLM_HUB_WHISPER_COMMAND", "never-run-server"),
            ("LLM_HUB_WHISPER_MODELS", "whisper-large-v3"),
        ]);

        let payload = refresh_models(&state).await;

        assert!(state.is_upstream_idle("whisper"));
        assert_eq!(state.upstream_health().get("whisper"), None);
        assert!(
            payload["data"]
                .as_array()
                .unwrap()
                .iter()
                .any(|m| m["id"] == "whisper/whisper-large-v3")
        );
        state.set_upstream_health("whisper", true, "test");
        assert!(!state.is_upstream_idle("whisper"));
    }

    #[tokio::test]
    async fn copilot_models_advertise_the_learned_or_seeded_prompt_limit() {
        let listed = |id: &str| {
            json!({"id": id, "supported_endpoints": ["/v1/messages"],
                   "capabilities": {"limits": {"max_prompt_tokens": 136_000}}})
        };
        let models = json!([
            listed("claude-opus-5.5"),
            listed("claude-sonnet-5.6"),
            listed("claude-haiku-4.5"),
            listed("gpt-9")
        ]);
        let (github, _copilot) = copilot_upstream(models, Duration::ZERO, None).await;
        let state = copilot_state(&github.uri());
        state
            .model_limits()
            .learn("copilot", "claude-haiku-4.5", 180_000, 0);

        let payload = refresh_models(&state).await;

        let window = |id: &str| {
            let model = payload["data"]
                .as_array()
                .unwrap()
                .iter()
                .find(|m| m["id"] == id)
                .unwrap_or_else(|| panic!("{id} missing from {payload}"));
            assert_eq!(model["context_window"], model["max_input_tokens"]);
            model["max_input_tokens"].as_u64()
        };
        assert_eq!(window("copilot/claude-opus-5-5[1m]"), Some(1_000_000));
        assert_eq!(window("copilot/claude-opus-5-5"), Some(200_000));
        assert_eq!(window("copilot/claude-sonnet-5-6[1m]"), Some(1_000_000));
        assert_eq!(window("copilot/claude-sonnet-5-6"), Some(200_000));
        assert_eq!(window("copilot/claude-haiku-4-5"), Some(180_000));
        assert_eq!(window("copilot/gpt-9"), Some(136_000));
    }

    #[tokio::test]
    async fn copilot_models_publish_known_output_and_limit_provenance() {
        let models = json!([
            {"id": "claude-opus-5.5", "supported_endpoints": ["/v1/messages"],
             "capabilities": {"limits": {"max_context_window_tokens": 328_000,
                                         "max_output_tokens": 128_000,
                                         "max_prompt_tokens": 200_000}}},
            {"id": "gpt-9", "supported_endpoints": ["/responses"],
             "capabilities": {"limits": {"max_prompt_tokens": 136_000}}}
        ]);
        let (github, _copilot) = copilot_upstream(models, Duration::ZERO, None).await;
        let state = copilot_state(&github.uri());
        state.model_limits().learn("copilot", "gpt-9", 180_000, 7);

        let payload = refresh_models(&state).await;

        let entry = |id: &str| {
            payload["data"]
                .as_array()
                .unwrap()
                .iter()
                .find(|m| m["id"] == id)
                .unwrap_or_else(|| panic!("{id} missing from {payload}"))
                .clone()
        };
        let opus = entry("copilot/claude-opus-5-5[1m]");
        assert_eq!(opus["max_input_tokens"], CONTEXT_TOKENS_1M);
        assert_eq!(opus["context_length"], CONTEXT_TOKENS_1M);
        assert_eq!(opus["context_window"], CONTEXT_TOKENS_1M);
        assert_eq!(opus["max_output_tokens"], 128_000);
        assert_eq!(
            opus[LIMITS_FIELD],
            json!({
                "input": {"value": CONTEXT_TOKENS_1M, "source": "seeded",
                          "confidence": 0.85, "conflict": false},
                "context": {"value": 328_000, "source": "listed",
                            "confidence": LISTED_CONFIDENCE, "conflict": false},
                "output": {"value": 128_000, "source": "listed",
                           "confidence": LISTED_CONFIDENCE, "conflict": false},
            })
        );
        let gpt = entry("copilot/gpt-9");
        assert_eq!(gpt["max_input_tokens"], 180_000);
        assert!(gpt.get("max_output_tokens").is_none(), "{gpt}");
        let gpt_limits = gpt[LIMITS_FIELD].as_object().unwrap();
        assert_eq!(
            gpt_limits.keys().collect::<Vec<_>>(),
            ["input"],
            "unknown limits are omitted"
        );
        assert_eq!(gpt_limits["input"]["source"], "observed_rejection");
        assert_eq!(gpt_limits["input"]["observed_at"], 7);
        assert_eq!(gpt_limits["input"]["conflict"], true);
        let auto = entry("copilot/auto");
        assert!(auto.get(LIMITS_FIELD).is_none(), "{auto}");
    }

    #[test]
    fn entry_without_known_limits_has_no_provenance_object() {
        let item = json!({"id": "meta/muse-glimmer", "object": "model"});
        let local = profile("llama_swap", &[]);
        let descriptor = ModelDescriptors::describe(&local, &item, None);

        let out = rewrite_model(&local, &item, None, descriptor.as_ref()).remove(0);

        assert!(out.get(LIMITS_FIELD).is_none(), "{out}");
        assert!(out.get("max_output_tokens").is_none(), "{out}");
    }

    #[tokio::test]
    async fn refresh_builds_the_descriptor_snapshot_for_every_listed_model() {
        let models = json!([
            {"id": "claude-opus-5.5", "supported_endpoints": ["/v1/messages"]},
            {"id": "auto", "supported_endpoints": ["/chat/completions"]}
        ]);
        let (github, _copilot) = copilot_upstream(models, Duration::ZERO, None).await;
        let state = state_from(&[
            ("LLM_HUB_PROFILES", "copilot,local"),
            ("LLM_HUB_COPILOT_BASE_URL", DEAD_BASE_URL),
            ("LLM_HUB_COPILOT_AUTH", CopilotFlow::Opencode.auth_value()),
            ("LLM_HUB_COPILOT_GITHUB_API_URL", &github.uri()),
            ("LLM_HUB_LOCAL_BASE_URL", DEAD_BASE_URL),
            ("LLM_HUB_LOCAL_MODELS", "qwen"),
        ]);
        assert_eq!(state.model_descriptors().len(), 0);

        refresh_models(&state).await;

        let snapshot = state.model_descriptors();
        let opus = snapshot.get("copilot/claude-opus-5-5[1m]").unwrap();
        assert_eq!(opus.input.as_ref().unwrap().value, CONTEXT_TOKENS_1M);
        assert_eq!(opus.endpoints, ["/v1/messages"]);
        assert!(
            snapshot.for_model("local", "qwen").is_some(),
            "a dead profile's static models are described"
        );
        assert_eq!(
            snapshot.get("copilot/auto"),
            None,
            "Auto selectors are not concrete models"
        );
        assert_eq!(snapshot.len(), 2);
    }

    #[tokio::test]
    async fn limit_learned_from_a_rejection_wins_after_the_next_refresh() {
        let models = json!([{"id": "gpt-9", "supported_endpoints": ["/responses"],
                              "capabilities": {"limits": {"max_prompt_tokens": 136_000}}}]);
        let (github, _copilot) = copilot_upstream(models, Duration::ZERO, None).await;
        let state = copilot_state(&github.uri());
        refresh_models(&state).await;
        let before = state.model_descriptors();
        assert_eq!(
            before.for_model("copilot", "gpt-9").unwrap().input,
            Some(LimitEvidence::new(
                136_000,
                EvidenceSource::Listed,
                "copilot:/v1/messages",
                LISTED_CONFIDENCE
            ))
        );
        let rejection = json!({"error": {"code": "model_max_prompt_tokens_exceeded",
            "message": "prompt token count of 400000 exceeds the limit of 300000"}});

        state.learn_prompt_limit("copilot", "gpt-9", rejection.to_string().as_bytes());
        refresh_models(&state).await;

        let input = state
            .model_descriptors()
            .for_model("copilot", "gpt-9")
            .unwrap()
            .input
            .clone()
            .unwrap();
        assert_eq!(input.value, 300_000);
        assert_eq!(input.source, EvidenceSource::ObservedRejection);
        assert!(input.conflict);
        assert_eq!(
            before
                .for_model("copilot", "gpt-9")
                .unwrap()
                .input
                .as_ref()
                .unwrap()
                .value,
            136_000,
            "a reader keeps the snapshot it loaded"
        );
    }

    #[tokio::test]
    async fn restored_catalog_builds_descriptors_before_any_fetch() {
        let dir = tempfile::tempdir().unwrap();
        let store = sqlite_store(&dir.path().join("hub.db"));
        store
            .save_model_catalog("copilot", &[opus_catalog()[0].clone()])
            .unwrap();
        let restarted = copilot_state_with_store(DEAD_BASE_URL, Some(store));

        restore_catalogs(&restarted);

        let snapshot = restarted.model_descriptors();
        let opus = snapshot.for_model("copilot", "claude-opus-5-5").unwrap();
        assert_eq!(opus.input.as_ref().unwrap().source, EvidenceSource::Seeded);
        assert_eq!(snapshot.len(), 1);
    }

    #[tokio::test]
    async fn restart_restores_saved_catalog_before_any_fetch() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("hub.db");
        let (github, _copilot) = copilot_upstream(opus_catalog(), Duration::ZERO, None).await;
        let first_run = copilot_state_with_store(&github.uri(), Some(sqlite_store(&db)));
        refresh_models(&first_run).await;
        drop(first_run);

        let restarted = copilot_state_with_store(DEAD_BASE_URL, Some(sqlite_store(&db)));
        restore_catalogs(&restarted);

        assert_eq!(
            restarted.upstream_model("copilot", "claude-opus-5-5"),
            Some(UpstreamModel {
                upstream_id: "claude-opus-5.5".to_string(),
                native_messages: true,
            })
        );
        assert_eq!(
            restarted.copilot_catalog("copilot")[0]["id"],
            "claude-opus-5.5"
        );
    }

    #[tokio::test]
    async fn failed_fetch_after_restart_lists_the_restored_catalog() {
        let dir = tempfile::tempdir().unwrap();
        let store = sqlite_store(&dir.path().join("hub.db"));
        let saved = [
            json!({"id": "claude-opus-5.5", "supported_endpoints": ["/v1/messages"]}),
            json!({"id": "claude-haiku-4.5", "supported_endpoints": ["/v1/messages"]}),
        ];
        store.save_model_catalog("copilot", &saved).unwrap();
        let restarted = copilot_state_with_store(DEAD_BASE_URL, Some(store));
        restore_catalogs(&restarted);

        let payload = enabled_models(&restarted).await;

        let listed = profile_ids(&payload);
        assert_eq!(listed.len(), 7, "unexpected list {payload}");
        assert!(
            listed
                .iter()
                .any(|id| id.starts_with("copilot/claude-opus-5-5"))
        );
        assert!(listed.contains(&"copilot/claude-opus-5-5[1m]"));
        assert!(listed.contains(&"copilot/claude-haiku-4-5"));
        assert!(listed.contains(&"copilot/auto"));
        assert_eq!(restarted.model_cache().unwrap().payload, payload);
    }

    #[tokio::test]
    async fn refresh_writes_the_store_only_when_the_catalog_changed() {
        let dir = tempfile::tempdir().unwrap();
        let (github, copilot) = copilot_upstream(opus_catalog(), Duration::ZERO, None).await;
        let state = copilot_state_with_store(
            &github.uri(),
            Some(sqlite_store(&dir.path().join("hub.db"))),
        );
        refresh_models(&state).await;
        assert_eq!(stored_ids(&state), ["claude-opus-5.5"]);
        let sentinel = [json!({"id": "sentinel"})];
        state
            .store()
            .unwrap()
            .save_model_catalog("copilot", &sentinel)
            .unwrap();

        refresh_models(&state).await;
        assert_eq!(stored_ids(&state), ["sentinel"]);

        copilot.reset().await;
        let changed = json!([{"id": "claude-opus-5.5"}, {"id": "gpt-5.5"}]);
        mount_models(&copilot, changed, Duration::ZERO, None).await;
        refresh_models(&state).await;
        assert_eq!(stored_ids(&state), ["claude-opus-5.5", "gpt-5.5"]);
        assert!(state.upstream_model("copilot", "gpt-5.5").is_some());
    }

    #[tokio::test]
    async fn missing_catalog_holds_requests_on_one_shared_fetch() {
        let delay = Duration::from_millis(200);
        let (github, _copilot) = copilot_upstream(opus_catalog(), delay, Some(1)).await;
        let url = serve_mapping_probe(copilot_state(&github.uri())).await;
        let client = crate::services::http_client::client();

        let (first, second) = tokio::join!(client.post(&url).send(), client.post(&url).send());

        assert_eq!(first.unwrap().text().await.unwrap(), "claude-opus-5.5");
        assert_eq!(second.unwrap().text().await.unwrap(), "claude-opus-5.5");
    }

    #[tokio::test]
    async fn restored_catalog_lets_requests_through_without_a_fetch() {
        let (github, _copilot) = copilot_upstream(opus_catalog(), Duration::ZERO, Some(0)).await;
        let state = copilot_state(&github.uri());
        let entry = UpstreamModel {
            upstream_id: "claude-opus-5.5".to_string(),
            native_messages: true,
        };
        state.set_upstream_models(
            "copilot",
            HashMap::from([("claude-opus-5-5".to_string(), entry)]),
        );
        let url = serve_mapping_probe(state).await;

        let response = crate::services::http_client::client()
            .post(&url)
            .send()
            .await
            .unwrap();

        assert_eq!(response.text().await.unwrap(), "claude-opus-5.5");
    }

    fn copilot_profile() -> ProfileConfig {
        copilot_state(DEAD_BASE_URL).config().profiles[0].clone()
    }

    fn ids(payload: &Value) -> Vec<&str> {
        payload["data"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|model| model["id"].as_str())
            .collect()
    }

    /// The ids of the profile models, without the virtual `hub/*` Smart Auto entries.
    fn profile_ids(payload: &Value) -> Vec<&str> {
        ids(payload)
            .into_iter()
            .filter(|id| !id.starts_with("hub/"))
            .collect()
    }

    /// The entries a profile advertises, without the virtual `hub/*` Smart Auto entries.
    fn profile_entries(payload: &Value) -> Vec<&Value> {
        payload["data"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|model| model["owned_by"] != HubSelector::NAMESPACE)
            .collect()
    }

    #[tokio::test]
    async fn cached_list_is_served_without_fan_out() {
        let upstream = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path(MODELS_PATH))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({"data": []})))
            .expect(0)
            .mount(&upstream)
            .await;
        let state = state_from(&[
            ("LLM_HUB_PROFILES", "proxy"),
            ("LLM_HUB_PROXY_BASE_URL", &upstream.uri()),
        ]);
        let cached = json!({"object": "list", "data": [{"id": "proxy/old", "owned_by": "proxy"}]});
        state.set_model_cache(cached);

        let Json(payload) = list_models(
            State(state),
            Query(ProfilesQuery::default()),
            HeaderMap::new(),
        )
        .await;

        assert_eq!(ids(&payload), ["proxy/old"]);
    }

    fn cached_proxy_state() -> AppState {
        let state = state_from(&[
            ("LLM_HUB_PROFILES", "proxy"),
            ("LLM_HUB_PROXY_BASE_URL", "http://127.0.0.1:1"),
        ]);
        state.set_model_cache(json!({"object": "list", "data": [
            {"id": "proxy/a", "owned_by": "proxy"},
            {"id": "proxy/b", "owned_by": "proxy"},
        ]}));
        state
    }

    async fn listed(state: &AppState, include_excluded: bool) -> Value {
        let query = ProfilesQuery {
            profiles: None,
            include_excluded: Some(include_excluded),
        };
        let Json(payload) = list_models(State(state.clone()), Query(query), HeaderMap::new()).await;
        payload
    }

    #[tokio::test]
    async fn a_cooled_profile_is_not_listed_but_the_full_list_keeps_it() {
        let state = cached_proxy_state();
        state.model_health().cool_profile(
            "proxy",
            std::time::Duration::from_mins(10),
            "out of credits".into(),
            std::time::Instant::now(),
        );

        assert!(ids(&listed(&state, false).await).is_empty());
        assert_eq!(ids(&listed(&state, true).await), ["proxy/a", "proxy/b"]);
        assert!(ids(&available_models(&state).await).is_empty());
        assert_eq!(ids(&enabled_models(&state).await), ["proxy/a", "proxy/b"]);
    }

    #[tokio::test]
    async fn a_model_with_its_quota_window_used_up_is_not_listed() {
        let state = cached_proxy_state();
        let now = crate::services::store::now_ms();
        state.quota().set_test_limit("proxy", "a", Some(1));
        assert!(state.quota().count_test_request("proxy", "a", now));

        assert_eq!(ids(&listed(&state, false).await), ["proxy/b"]);
    }

    #[tokio::test]
    async fn a_healthy_profile_keeps_every_model() {
        let state = cached_proxy_state();
        assert_eq!(ids(&listed(&state, false).await), ["proxy/a", "proxy/b"]);
    }

    #[tokio::test]
    async fn empty_cache_fans_out_once() {
        let upstream = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path(MODELS_PATH))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({"data": [{"id": "m"}]})))
            .expect(1)
            .mount(&upstream)
            .await;
        let state = state_from(&[
            ("LLM_HUB_PROFILES", "proxy"),
            ("LLM_HUB_PROXY_BASE_URL", &upstream.uri()),
        ]);

        let Json(payload) = list_models(
            State(state),
            Query(ProfilesQuery::default()),
            HeaderMap::new(),
        )
        .await;

        assert_eq!(profile_ids(&payload), ["proxy/m"]);
    }

    #[test]
    fn copilot_claude_ids_dash_only_digit_dot_digit() {
        let copilot = copilot_profile();
        assert_eq!(
            advertised_bare_id(&copilot, "claude-opus-4.5"),
            "claude-opus-4-5"
        );
        assert_eq!(
            advertised_bare_id(&copilot, "claude-3.5-sonnet"),
            "claude-3-5-sonnet"
        );
        assert_eq!(
            advertised_bare_id(&copilot, "claude-sonnet-4"),
            "claude-sonnet-4"
        );
        assert_eq!(advertised_bare_id(&copilot, "claude-v.1"), "claude-v.1");
        assert_eq!(advertised_bare_id(&copilot, "gpt-4.1"), "gpt-4.1");
    }

    #[test]
    fn static_profile_claude_ids_keep_dots() {
        assert_eq!(
            advertised_bare_id(&profile("proxy", &[]), "claude-opus-4.5"),
            "claude-opus-4.5"
        );
    }

    fn assert_canonical_auto_descriptions(payload: &Value) {
        let entries = profile_entries(payload);
        let descriptions: Vec<&str> = entries[2..]
            .iter()
            .map(|model| model["description"].as_str().unwrap())
            .collect();
        let unique: std::collections::HashSet<_> = descriptions.iter().collect();
        assert_eq!(unique.len(), 4);
        assert!(
            descriptions
                .iter()
                .all(|text| !text.contains("conversation"))
        );
        assert_eq!(
            AutoTier::from_model("auto-balance"),
            Some(AutoTier::Balance)
        );
    }

    #[tokio::test]
    async fn copilot_listing_its_own_auto_ids_is_not_duplicated() {
        let catalog = json!([
            {"id": "auto", "name": "Copilot Auto"},
            {"id": "auto-balance", "description": "repeated conversation text"},
            {"id": "auto-balanced"},
            {"id": "auto-eco"},
            {"id": "auto-max"},
            {"id": "auto-fast", "name": "Copilot Auto Fast"},
        ]);
        let (github, _copilot) = copilot_upstream(catalog, Duration::ZERO, None).await;
        let state = copilot_state(&github.uri());

        let payload = refresh_models(&state).await;

        assert_eq!(
            profile_ids(&payload),
            [
                "copilot/auto-efficiency",
                "copilot/auto",
                "copilot/auto-intelligence",
                "copilot/auto-fast",
            ]
        );
    }

    #[tokio::test]
    async fn copilot_refresh_advertises_dashed_ids_and_records_catalog() {
        let github = MockServer::start().await;
        let copilot = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/copilot_internal/user"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "chat_enabled": true,
                "endpoints": {"api": copilot.uri()},
            })))
            .mount(&github)
            .await;
        Mock::given(method("GET"))
            .and(path(MODELS_PATH))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({"data": [
                {"id": "claude-opus-4.5", "supported_endpoints": ["/chat/completions", "/v1/messages"]},
                {"id": "gpt-4.1", "supported_endpoints": ["/chat/completions"]},
            ]})))
            .mount(&copilot)
            .await;
        let state = copilot_state(&github.uri());

        let payload = refresh_models(&state).await;

        assert_eq!(
            profile_ids(&payload),
            [
                "copilot/claude-opus-4-5",
                "copilot/gpt-4.1",
                "copilot/auto-efficiency",
                "copilot/auto",
                "copilot/auto-intelligence",
                "copilot/auto-fast",
            ]
        );
        assert_eq!(state.copilot_catalog("copilot")[0]["id"], "claude-opus-4.5");
        let entries = profile_entries(&payload);
        let labels: Vec<&str> = entries[2..]
            .iter()
            .map(|model| model["display_name"].as_str().unwrap())
            .collect();
        assert_eq!(
            labels,
            [
                "Auto (Efficiency) · copilot",
                "Auto (Balance) · copilot",
                "Auto (Intelligence) · copilot",
                "Auto (Fast) · copilot",
            ]
        );
        assert_canonical_auto_descriptions(&payload);
        let auto = &payload["data"][2];
        assert_eq!(auto["type"], "model");
        assert_eq!(
            auto["supported_endpoints"],
            json!(["/chat/completions", "/responses", "/v1/messages"])
        );
        let Json(settings) = crate::routes::claude_code::settings(
            State(state.clone()),
            Query(ProfilesQuery::default()),
            HeaderMap::new(),
        )
        .await;
        let options = settings["modelPicker"]["options"].as_array().unwrap();
        for (model, label) in [
            ("copilot/auto", "Auto (Balance) · copilot"),
            ("copilot/auto-efficiency", "Auto (Efficiency) · copilot"),
            ("copilot/auto-intelligence", "Auto (Intelligence) · copilot"),
            ("copilot/auto-fast", "Auto (Fast) · copilot"),
        ] {
            assert!(
                options
                    .iter()
                    .any(|option| option["model"] == model && option["label"] == label),
                "{model} missing from {settings}"
            );
        }
        assert_eq!(
            state.upstream_model("copilot", "claude-opus-4-5"),
            Some(UpstreamModel {
                upstream_id: "claude-opus-4.5".to_string(),
                native_messages: true,
            })
        );
        assert_eq!(
            state.upstream_model("copilot", "gpt-4.1"),
            Some(UpstreamModel {
                upstream_id: "gpt-4.1".to_string(),
                native_messages: false,
            })
        );
        assert_eq!(state.upstream_model("copilot", "claude-opus-4.5"), None);
    }

    #[test]
    fn rewrite_model_adds_display_name_and_description() {
        let mut labelled = profile("llmgw", &[]);
        labelled.display_name = Some("Gateway".to_string());
        let out = rewrite_model(&labelled, &json!({"id": "gpt-4.1"}), None, None).remove(0);
        assert_eq!(out["display_name"], "gpt-4.1 · Gateway");
        assert_eq!(out["description"], "via llm-hub profile Gateway");
    }

    #[test]
    fn static_models_add_display_name_and_description() {
        let models = static_models(&profile("local", &["qwen3"]));
        assert_eq!(models[0]["display_name"], "qwen3 · local");
        assert_eq!(models[0]["description"], "via llm-hub profile local");
    }

    fn docs_table() -> HashMap<String, String> {
        HashMap::from([
            (
                "gpt-6-luna".to_string(),
                "Fast help with simple tasks.".to_string(),
            ),
            ("claude-opus-4-8".to_string(), "Deep reasoning.".to_string()),
            (
                "claude-opus-4-8-fast".to_string(),
                "Quick Opus.".to_string(),
            ),
            (
                "auto-fast".to_string(),
                "Docs text for an Auto tier.".to_string(),
            ),
        ])
    }

    /// Runs the post-pass on one model and returns its description afterwards.
    fn described(id: &str, description: &str, copilot_profiles: &[&str]) -> String {
        let mut models = [json!({"id": id, "description": description})];
        let profiles: HashSet<&str> = copilot_profiles.iter().copied().collect();
        annotate_copilot_descriptions(&mut models, &profiles, &docs_table());
        models[0]["description"]
            .as_str()
            .unwrap_or_default()
            .to_string()
    }

    #[test]
    fn copilot_model_takes_the_docs_description() {
        assert_eq!(
            described(
                "copilot/gpt-6-luna",
                "via llm-hub profile copilot",
                &["copilot"]
            ),
            "Fast help with simple tasks."
        );
    }

    #[test]
    fn copilot_dotted_fast_model_takes_its_dashed_docs_row() {
        assert_eq!(
            described(
                "copilot/claude-opus-4.8-fast",
                "via llm-hub profile copilot",
                &["copilot"]
            ),
            "Quick Opus."
        );
    }

    #[test]
    fn copilot_1m_model_takes_the_base_docs_row() {
        assert_eq!(
            described(
                "copilot/claude-opus-4-8[1m]",
                "via llm-hub profile copilot",
                &["copilot"]
            ),
            "Deep reasoning."
        );
    }

    #[test]
    fn copilot_model_without_docs_row_keeps_profile_text() {
        assert_eq!(
            described(
                "copilot/mai-code-1.1-flash",
                "via llm-hub profile copilot",
                &["copilot"]
            ),
            "via llm-hub profile copilot"
        );
    }

    #[test]
    fn copilot_auto_tier_keeps_its_own_description() {
        let tier_text = AutoTier::Fast.description();
        assert_eq!(
            described("copilot/auto-fast", tier_text, &["copilot"]),
            tier_text
        );
    }

    #[test]
    fn non_copilot_model_with_a_docs_row_keeps_profile_text() {
        assert_eq!(
            described(
                "local/gpt-6-luna",
                "via llm-hub profile local",
                &["copilot"]
            ),
            "via llm-hub profile local"
        );
    }

    #[tokio::test]
    async fn anthropic_version_header_adds_anthropic_list_fields() {
        let state = state_from(&[
            ("LLM_HUB_PROFILES", "proxy"),
            ("LLM_HUB_PROXY_BASE_URL", DEAD_BASE_URL),
        ]);
        state.set_model_cache(json!({"object": "list", "data": [
            {"id": "proxy/claude-a", "owned_by": "proxy"},
            {"id": "proxy/claude-b", "owned_by": "proxy"},
        ]}));
        let mut headers = HeaderMap::new();
        headers.insert(ANTHROPIC_VERSION_HEADER, "2023-06-01".parse().unwrap());

        let Json(payload) =
            list_models(State(state), Query(ProfilesQuery::default()), headers).await;

        assert_eq!(payload["has_more"], false);
        assert_eq!(payload["first_id"], "proxy/claude-a");
        assert_eq!(payload["last_id"], "proxy/claude-b");
        assert_eq!(payload["data"][0]["type"], "model");
        assert_eq!(payload["object"], "list");
    }

    #[tokio::test]
    async fn no_anthropic_version_header_keeps_openai_list() {
        let state = state_from(&[
            ("LLM_HUB_PROFILES", "proxy"),
            ("LLM_HUB_PROXY_BASE_URL", DEAD_BASE_URL),
        ]);
        state.set_model_cache(
            json!({"object": "list", "data": [{"id": "proxy/m", "owned_by": "proxy"}]}),
        );

        let Json(payload) = list_models(
            State(state),
            Query(ProfilesQuery::default()),
            HeaderMap::new(),
        )
        .await;

        assert!(payload.get("has_more").is_none());
        assert!(payload["data"][0].get("type").is_none());
    }

    fn alias_state(aliases: &[(&str, &str)], models: Value) -> (AppState, tempfile::TempDir) {
        use crate::schemas::alias_record::AliasRecord;

        let dir = tempfile::tempdir().unwrap();
        let store = sqlite_store(&dir.path().join("hub.db"));
        for (name, target) in aliases {
            store
                .insert_alias(&AliasRecord {
                    name: (*name).to_owned(),
                    target: (*target).to_owned(),
                    created_ms: 1,
                    updated_ms: 1,
                })
                .unwrap();
        }
        let state = state_with_store(
            &[
                ("LLM_HUB_PROFILES", "copilot,ivrit"),
                ("LLM_HUB_COPILOT_BASE_URL", DEAD_BASE_URL),
                ("LLM_HUB_IVRIT_BASE_URL", DEAD_BASE_URL),
            ],
            Some(store),
        );
        state.set_model_cache(models);
        (state, dir)
    }

    #[tokio::test]
    async fn a_served_alias_is_listed_and_marked_with_its_target() {
        let (state, _dir) = alias_state(
            &[("opus", "ivrit/whisper")],
            json!({"object": "list", "data": [
                {"id": "ivrit/whisper", "owned_by": "ivrit"},
            ]}),
        );

        let Json(payload) = list_models(
            State(state),
            Query(ProfilesQuery::default()),
            HeaderMap::new(),
        )
        .await;

        let entry = payload["data"]
            .as_array()
            .unwrap()
            .iter()
            .find(|model| model["id"] == "opus")
            .unwrap();
        assert_eq!(entry["llm_hub_alias"], true);
        assert_eq!(entry["llm_hub_alias_target"], "ivrit/whisper");
        assert_eq!(entry["owned_by"], "alias");
    }

    #[tokio::test]
    async fn an_alias_whose_target_is_not_served_is_not_listed() {
        let (state, _dir) = alias_state(
            &[("opus", "anthropic/claude-opus-4.5")],
            json!({"object": "list", "data": [
                {"id": "ivrit/whisper", "owned_by": "ivrit"},
            ]}),
        );

        let Json(payload) = list_models(
            State(state),
            Query(ProfilesQuery::default()),
            HeaderMap::new(),
        )
        .await;

        assert!(!ids(&payload).contains(&"opus"));
    }

    #[tokio::test]
    async fn the_profile_filter_drops_an_alias_outside_it() {
        let (state, _dir) = alias_state(
            &[("opus", "ivrit/whisper")],
            json!({"object": "list", "data": [
                {"id": "copilot/auto", "owned_by": "copilot"},
                {"id": "ivrit/whisper", "owned_by": "ivrit"},
            ]}),
        );

        let Json(copilot_only) = list_models(
            State(state.clone()),
            Query(ProfilesQuery {
                profiles: Some("copilot".to_owned()),
                include_excluded: None,
            }),
            HeaderMap::new(),
        )
        .await;
        let Json(ivrit_only) = list_models(
            State(state),
            Query(ProfilesQuery {
                profiles: Some("ivrit".to_owned()),
                include_excluded: None,
            }),
            HeaderMap::new(),
        )
        .await;

        assert!(!ids(&copilot_only).contains(&"opus"));
        assert!(ids(&ivrit_only).contains(&"opus"));
    }

    fn two_profile_state() -> AppState {
        let state = state_from(&[
            ("LLM_HUB_PROFILES", "copilot,ivrit,local"),
            ("LLM_HUB_COPILOT_BASE_URL", DEAD_BASE_URL),
            ("LLM_HUB_IVRIT_BASE_URL", DEAD_BASE_URL),
            ("LLM_HUB_LOCAL_BASE_URL", DEAD_BASE_URL),
        ]);
        state.set_model_cache(json!({"object": "list", "data": [
            {"id": "copilot/auto", "owned_by": "copilot"},
            {"id": "local/qwen", "owned_by": "local"},
            {"id": "ivrit/whisper", "owned_by": "ivrit"},
        ]}));
        state
    }

    #[tokio::test]
    async fn profiles_header_limits_the_list() {
        let mut headers = HeaderMap::new();
        headers.insert(ProfileFilter::HEADER, "copilot, ivrit".parse().unwrap());
        headers.insert(ANTHROPIC_VERSION_HEADER, "2023-06-01".parse().unwrap());

        let Json(payload) = list_models(
            State(two_profile_state()),
            Query(ProfilesQuery::default()),
            headers,
        )
        .await;

        assert_eq!(ids(&payload), ["copilot/auto", "ivrit/whisper"]);
        assert_eq!(payload["last_id"], "ivrit/whisper");
    }

    #[tokio::test]
    async fn profiles_query_limits_the_list() {
        let query = ProfilesQuery {
            profiles: Some("local".to_string()),
            include_excluded: None,
        };

        let Json(payload) =
            list_models(State(two_profile_state()), Query(query), HeaderMap::new()).await;

        assert_eq!(ids(&payload), ["local/qwen"]);
    }

    #[tokio::test]
    async fn no_profiles_filter_lists_everything() {
        let Json(payload) = list_models(
            State(two_profile_state()),
            Query(ProfilesQuery::default()),
            HeaderMap::new(),
        )
        .await;

        assert_eq!(
            ids(&payload),
            ["copilot/auto", "ivrit/whisper", "local/qwen"]
        );
    }

    fn profile(name: &str, static_ids: &[&str]) -> ProfileConfig {
        ProfileConfig {
            name: name.to_string(),
            display_name: None,
            base_url: String::new(),
            api_key: String::new(),
            extra_headers: Vec::new(),
            timeout_ms: None,
            enabled: true,
            static_models: static_ids.iter().map(|id| (*id).to_string()).collect(),
            pricing: TokenRates::default(),
            model_prices: HashMap::new(),
            managed: None,
            copilot: None,
            peer: None,
            keep_warm: true,
            exclude_models: Vec::new(),
            first_byte_timeout_ms: None,
            budget_monthly_usd: None,
            quota_cooldown: None,
            bedrock_chat_cache: None,
            data_policy: crate::services::data_policy::DataPolicy::default(),
            provider: None,
            known_quota_requests_per_day: None,
            extra_api_keys: Vec::new(),
            local: None,
            tuner: crate::configs::local_tuner_config::LocalTunerConfig::default(),
        }
    }

    #[test]
    fn named_models_are_listed_when_the_upstream_lists_none_of_them() {
        let zai = profile("zai", &["glm-4.7-flash", "*-free"]);
        let paid = json!({ "id": "glm-5.3" });
        let named = json!({ "id": "glm-4.7-flash" });

        let added = unlisted_named_models(&zai, &[&paid]);

        assert_eq!(added, vec![named.clone()]);
        assert!(unlisted_named_models(&zai, &[&paid, &named]).is_empty());
        assert!(unlisted_named_models(&profile("groq", &[]), &[&paid]).is_empty());
    }

    fn chat_model(qualified_id: &str, input: u64, output: Option<u64>) -> ModelDescriptor {
        let limit = |value: u64| {
            LimitEvidence::new(
                value,
                crate::schemas::evidence_source::EvidenceSource::Listed,
                "test",
                0.9,
            )
        };
        ModelDescriptor {
            endpoints: vec!["/v1/messages".to_owned()],
            context: Some(limit(input)),
            input: Some(limit(input)),
            output: output.map(limit),
            ..ModelDescriptor::for_test(qualified_id)
        }
    }

    #[test]
    fn free_entries_advertise_auto_and_private_only_when_eligible_profiles_exist() {
        let config = HubConfig::from_map(&HashMap::from([
            ("LLM_HUB_PROFILES".into(), "private".into()),
            (
                "LLM_HUB_PRIVATE_BASE_URL".into(),
                "https://private.test/v1".into(),
            ),
            ("LLM_HUB_PRIVATE_PROVIDER".into(), "zen".into()),
            ("LLM_HUB_PRIVATE_DATA_POLICY".into(), "no-train".into()),
        ]))
        .unwrap();

        let entries = free_entries(&config);

        assert_eq!(
            entries
                .iter()
                .map(|row| row["id"].as_str().unwrap())
                .collect::<Vec<_>>(),
            ["free/auto", "free/private"]
        );
    }

    #[test]
    fn smart_auto_entries_advertise_the_minimum_of_their_pool() {
        let snapshot = ModelDescriptorSnapshot::new(vec![
            chat_model("copilot/big", CONTEXT_TOKENS_1M, Some(128_000)),
            chat_model("copilot/small", 200_000, None),
        ]);

        let config = HubConfig::from_map(&HashMap::new()).unwrap();
        let entries = smart_auto_entries(&config, &snapshot, &rules(None));
        let entry = |id: &str| {
            entries
                .iter()
                .find(|model| model["id"] == id)
                .unwrap_or_else(|| panic!("{id} missing"))
        };

        let balance = entry("hub/smart-auto-balance");
        assert_eq!(balance["owned_by"], "hub");
        assert_eq!(balance["recommended"], true);
        assert_eq!(balance["display_name"], "Smart Auto (Balance)");
        assert_eq!(balance["context_length"], 200_000);
        assert_eq!(balance["max_input_tokens"], 200_000);
        assert!(balance.get("max_output_tokens").is_none(), "{balance}");

        let long = entry("hub/smart-auto-long-balance");
        assert_eq!(long["recommended"], false);
        assert_eq!(long["display_name"], "Smart Auto (Balance, 1M context)");
        assert_eq!(long["context_length"], CONTEXT_TOKENS_1M);
        assert_eq!(long["max_output_tokens"], 128_000);
    }

    #[test]
    fn smart_auto_entry_advertises_vision_only_when_its_pool_can_read_images() {
        let blind_pool =
            ModelDescriptorSnapshot::new(vec![chat_model("copilot/blind", 200_000, None)]);
        let config = HubConfig::from_map(&HashMap::new()).unwrap();
        let entries = smart_auto_entries(&config, &blind_pool, &rules(None));
        let balance = entries
            .iter()
            .find(|model| model["id"] == "hub/smart-auto-balance")
            .unwrap();
        assert_eq!(balance["capabilities"]["supports"]["vision"], false);

        let mut seeing = chat_model("copilot/sees", 200_000, None);
        seeing.vision = Some(true);
        let seeing_pool = ModelDescriptorSnapshot::new(vec![seeing]);
        let entries = smart_auto_entries(&config, &seeing_pool, &rules(None));
        let balance = entries
            .iter()
            .find(|model| model["id"] == "hub/smart-auto-balance")
            .unwrap();
        assert_eq!(balance["capabilities"]["supports"]["vision"], true);
    }

    fn remote_config() -> HubConfig {
        HubConfig::from_map(&HashMap::from([
            ("LLM_HUB_PROFILES".to_owned(), "copilot".to_owned()),
            (
                "LLM_HUB_COPILOT_BASE_URL".to_owned(),
                DEAD_BASE_URL.to_owned(),
            ),
        ]))
        .unwrap()
    }

    fn rules(json: Option<&str>) -> Arc<LoadedRules> {
        let dir = std::env::temp_dir().join("llm-hub-models-rules-absent");
        crate::services::smart_auto_rules::SmartAutoRulesStore::open(&dir, json)
            .unwrap()
            .current()
    }

    #[test]
    fn smart_auto_entries_leave_out_models_the_active_rules_exclude() {
        let snapshot = ModelDescriptorSnapshot::new(vec![
            chat_model("copilot/known", 272_000, Some(128_000)),
            ModelDescriptor {
                chat: true,
                ..ModelDescriptor::for_test("local/unknown")
            },
        ]);

        let config = HubConfig::from_map(&HashMap::new()).unwrap();
        let unruled = smart_auto_entries(&config, &snapshot, &rules(None));
        let ruled = smart_auto_entries(
            &config,
            &snapshot,
            &rules(Some(r#"{"exclude":["local/*"]}"#)),
        );

        let balance = |entries: &[Value]| {
            entries
                .iter()
                .find(|model| model["id"] == "hub/smart-auto-balance")
                .cloned()
                .unwrap()
        };
        assert!(balance(&unruled).get("context_window").is_none());
        let balance = balance(&ruled);
        assert_eq!(balance["context_window"], 272_000);
        assert_eq!(balance["max_output_tokens"], 128_000);
    }

    #[tokio::test]
    async fn a_local_profile_lists_its_registry_rows_without_starting_a_model() {
        let dir = tempfile::tempdir().unwrap();
        let registry = dir.path().join("registry.txt");
        std::fs::write(&registry, "a|org/a|a.gguf|1|4096\nb|org/b|b.gguf|2|32768\n").unwrap();
        let registry_var = registry.display().to_string();
        let state = state_from(&[
            ("LLM_HUB_PROFILES", "mac"),
            ("LLM_HUB_MAC_KIND", "local"),
            ("LLM_HUB_MAC_REGISTRY", &registry_var),
            ("LLM_HUB_MAC_LLAMA_BIN", "/nonexistent/llama"),
        ]);

        let payload = refresh_models(&state).await;

        let entry = |id: &str| {
            payload["data"]
                .as_array()
                .unwrap()
                .iter()
                .find(|model| model["id"] == id)
                .cloned()
                .unwrap_or_else(|| panic!("{id} missing from {payload}"))
        };
        assert_eq!(entry("mac/a")["context_length"], 4096);
        assert_eq!(entry("mac/b")["context_length"], 32768);
        assert!(
            state.local_pool().snapshot().is_empty(),
            "listing starts no model"
        );
        assert_eq!(state.upstream_health().get("mac").copied(), Some(true));
        let descriptors = state.model_descriptors();
        assert!(descriptors.iter().any(|d| d.qualified_id == "mac/a"));
    }

    #[test]
    fn smart_auto_entries_leave_out_the_models_of_a_local_profile() {
        let snapshot = ModelDescriptorSnapshot::new(vec![
            chat_model("copilot/known", 272_000, Some(128_000)),
            chat_model("mac/small", 4_096, None),
        ]);
        let local = HubConfig::from_map(&HashMap::from([
            ("LLM_HUB_PROFILES".to_owned(), "copilot,mac".to_owned()),
            (
                "LLM_HUB_COPILOT_BASE_URL".to_owned(),
                DEAD_BASE_URL.to_owned(),
            ),
            ("LLM_HUB_MAC_KIND".to_owned(), "local".to_owned()),
            (
                "LLM_HUB_MAC_REGISTRY".to_owned(),
                "/nonexistent/registry.txt".to_owned(),
            ),
        ]))
        .unwrap();
        let balance = |entries: Vec<Value>| {
            entries
                .into_iter()
                .find(|model| model["id"] == "hub/smart-auto-balance")
                .unwrap()
        };

        let remote = balance(smart_auto_entries(
            &remote_config(),
            &snapshot,
            &rules(None),
        ));
        let local = balance(smart_auto_entries(&local, &snapshot, &rules(None)));

        assert_eq!(remote["context_window"], 4_096);
        assert_eq!(local["context_window"], 272_000);
    }

    #[test]
    fn hub_entries_survive_the_enabled_profile_filter() {
        let mut payload = json!({"data": [
            {"id": "hub/smart-auto-balance", "owned_by": "hub"},
            {"id": "off/m", "owned_by": "off"},
        ]});

        filter_models(&mut payload, &[profile("local", &[])], false);

        assert_eq!(ids(&payload), ["hub/smart-auto-balance"]);
    }

    #[test]
    fn rewrite_claude_opus_advertises_bare_at_200k_and_1m_id_at_1m() {
        let item = json!({
            "id": "bedrock/anthropic.claude-opus-5",
            "object": "model",
            "max_input_tokens": CONTEXT_TOKENS_1M,
            "context_length": CONTEXT_TOKENS_1M,
        });
        let out = rewrite_model(&profile("llmgw", &[]), &item, None, None);
        assert_eq!(out.len(), 2, "{out:?}");
        assert_eq!(out[0]["id"], "llmgw/bedrock/anthropic.claude-opus-5");
        assert_eq!(out[0]["max_input_tokens"], 200_000);
        assert_eq!(out[0]["context_window"], 200_000);
        assert_eq!(out[1]["id"], "llmgw/bedrock/anthropic.claude-opus-5[1m]");
        assert_eq!(out[1]["max_input_tokens"], CONTEXT_TOKENS_1M);
        assert_eq!(out[1]["context_window"], CONTEXT_TOKENS_1M);
    }

    #[test]
    fn every_long_window_model_gets_a_1m_id_with_the_bare_ids_efforts() {
        for (id, window) in [
            ("azure/gpt-6.2-astra", 922_000),
            (
                "azure/future-model-9",
                crate::consts::LONG_CONTEXT_MIN_TOKENS,
            ),
            ("bedrock/anthropic.claude-opus-9", 2_000_000),
        ] {
            let item = json!({
                "id": id,
                "max_input_tokens": window,
                "capabilities": {"supports": {"reasoning_effort": ["low", "high", "max"]}},
            });
            let out = rewrite_model(&profile("llmgw", &[]), &item, None, None);
            assert_eq!(out.len(), 2, "{id}: {out:?}");
            assert_eq!(out[0]["id"], format!("llmgw/{id}"));
            assert_eq!(out[0]["max_input_tokens"], 200_000, "{id}");
            assert_eq!(out[1]["id"], format!("llmgw/{id}[1m]"));
            assert_eq!(out[1]["max_input_tokens"], window, "{id}");
            assert_eq!(out[1]["context_window"], window, "{id}");
            assert_eq!(out[0]["capabilities"], out[1]["capabilities"], "{id}");
        }
    }

    #[test]
    fn a_window_below_the_long_threshold_gets_no_1m_id() {
        for window in [272_000, 372_000, crate::consts::LONG_CONTEXT_MIN_TOKENS - 1] {
            let item = json!({"id": "grok-4.7", "max_input_tokens": window});
            let out = rewrite_model(&profile("copilot", &[]), &item, None, None);
            assert_eq!(out.len(), 1, "{window}");
            assert_eq!(out[0]["id"], "copilot/grok-4.7");
            assert_eq!(out[0]["max_input_tokens"], window);
        }
    }

    #[test]
    fn rewrite_claude_opus_200k_upstream_keeps_plain_id() {
        let item = json!({
            "id": "bedrock/anthropic.claude-opus-5",
            "object": "model",
            "max_input_tokens": 200_000,
        });
        let out = rewrite_model(&profile("llmgw", &[]), &item, None, None).remove(0);
        assert_eq!(out["id"], "llmgw/bedrock/anthropic.claude-opus-5");
        assert_eq!(out["max_input_tokens"], 200_000);
    }

    #[test]
    fn rewrite_local_model_keeps_plain_id() {
        let item = json!({"id": "meta/muse-glimmer", "object": "model"});
        let out = rewrite_model(&profile("llama_swap", &[]), &item, None, None).remove(0);
        assert_eq!(out["id"], "llama_swap/meta/muse-glimmer");
        assert!(out.get("max_input_tokens").is_none());
    }

    #[test]
    fn static_claude_sonnet_no_tokens_means_no_1m_suffix() {
        let models = static_models(&profile("llmgw", &["bedrock/anthropic.claude-sonnet-5"]));
        assert_eq!(models[0]["id"], "llmgw/bedrock/anthropic.claude-sonnet-5");
        assert!(models[0].get("max_input_tokens").is_none());
    }

    #[test]
    fn excluded_models_are_dropped_or_kept_tagged_for_the_ui() {
        let mut groq = profile("groq", &[]);
        groq.exclude_models = vec!["gpt-4*".into()];
        let profiles = vec![groq, profile("other", &[])];
        let payload = json!({
            "object": "list",
            "data": [
                {"id": "groq/gpt-4o", "owned_by": "groq"},
                {"id": "groq/gpt-4o[1m]", "owned_by": "groq"},
                {"id": "groq/llama", "owned_by": "groq"},
                {"id": "other/gpt-4o", "owned_by": "other"},
                {"id": "hub/smart-auto-balance", "owned_by": "hub"}
            ]
        });

        let mut hidden = payload.clone();
        filter_models(&mut hidden, &profiles, false);
        assert_eq!(
            ids(&hidden),
            ["groq/llama", "other/gpt-4o", "hub/smart-auto-balance"]
        );

        let mut kept = payload;
        filter_models(&mut kept, &profiles, true);
        let tagged: Vec<&str> = kept["data"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|model| model["llm_hub_excluded"] == true)
            .filter_map(|model| model["id"].as_str())
            .collect();
        assert_eq!(tagged, ["groq/gpt-4o", "groq/gpt-4o[1m]"]);
        assert_eq!(ids(&kept).len(), 5);
    }

    #[test]
    fn disabled_profile_models_only_enabled_profiles_remain() {
        let enabled = profile("enabled", &[]);
        let mut disabled = profile("disabled", &[]);
        disabled.enabled = false;
        let profiles = vec![enabled, disabled];
        let mut payload = json!({
            "object": "list",
            "data": [
                {"id": "enabled/model", "owned_by": "enabled"},
                {"id": "disabled/model", "owned_by": "disabled"},
                {"id": "unknown/model"}
            ]
        });

        filter_models(&mut payload, &profiles, false);

        assert_eq!(
            payload,
            json!({
                "object": "list",
                "data": [{"id": "enabled/model", "owned_by": "enabled"}]
            })
        );
    }

    #[tokio::test]
    async fn warm_up_fills_the_model_cache_before_it_returns() {
        let (github, _copilot) = copilot_upstream(opus_catalog(), Duration::ZERO, Some(1)).await;
        let state = copilot_state(&github.uri());
        assert!(state.model_cache().is_none());

        warm_up(&state, Duration::from_secs(5)).await;

        let cached = state.model_cache().expect("the warm-up fills the cache");
        assert!(cached.payload["data"].as_array().unwrap().iter().any(|m| {
            m["id"]
                .as_str()
                .is_some_and(|id| id.starts_with("copilot/claude-opus-5-5"))
        }));
        assert!(state.first_refresh().initialized());
    }

    #[tokio::test]
    async fn warm_up_returns_at_its_limit_while_the_fan_out_runs() {
        let (github, _copilot) =
            copilot_upstream(opus_catalog(), Duration::from_secs(3), None).await;
        let state = copilot_state(&github.uri());
        let started = tokio::time::Instant::now();

        warm_up(&state, Duration::from_millis(50)).await;

        assert!(started.elapsed() < Duration::from_millis(900));
        assert!(state.model_cache().is_none());
        assert!(!state.first_refresh().initialized());
    }
}
