use std::borrow::Cow;
use std::collections::HashSet;
use std::sync::Arc;
use std::time::{Duration, Instant};

use axum::body::Body;
use axum::extract::{Request, State};
use axum::http::{Extensions, HeaderMap, HeaderName, HeaderValue, Method, StatusCode};
use axum::response::Response;
use bytes::Bytes;
use futures_util::StreamExt;
use serde_json::Value;

use crate::configs::{HubConfig, ProfileConfig};
use crate::consts::{
    ANTHROPIC_UPSTREAM_PATH, AUTO_REASON_HEADER_MAX_CHARS, CONTEXT_1M_BETA_PREFIX,
    CONTEXT_TOKENS_1M, CONTEXT_TOKENS_200K, ERROR_REASON_MAX_CHARS, ERROR_STATUS_MIN,
    FIRST_BYTE_SCALE_FROM_TOKENS, FIRST_BYTE_TOKENS_PER_SECOND, HEADER_ANTHROPIC_BETA,
    HEADER_ATTEMPTS, HEADER_AUTO_PICK, HEADER_AUTO_REASON, HEADER_SERVED_MODEL, HEADER_TRANSFORMS,
    KEEP_WARM_CLIENT, MAX_MULTIPART_BYTES, MAX_TRANSFORM_BUFFER_BYTES, MEDIA_FALLBACK_CLIENT,
    PROMPT_REFUSAL_MARGIN_PERCENT, SEND_RETRY_DELAY, SSE_KEEPALIVE_FRAME, USAGE_SCRAPE_TAIL_BYTES,
};
use crate::dependencies::state::AppState;
use crate::ext::builtin::{AttemptNote, CLIENT_SESSION, TokenLimitFallback};
use crate::ext::{Api, AttemptTarget, ResponseFlow, ResponseTarget};
use crate::routes::models::{COPILOT_AUTO_MODEL, advertised_bare_id};
use crate::schemas::affinity_key::AffinityKey;
use crate::schemas::app_error::AppError;
use crate::schemas::attempt_outcome::{AttemptOutcome, OutcomeCode, OutcomeSource};
use crate::schemas::effort_level::EffortLevel;
use crate::schemas::error_body::ErrorBody;
use crate::schemas::hub_selector::HubSelector;
use crate::schemas::launch::profile_filter::ProfileFilter;
use crate::schemas::model_context::strip_window_suffix;
use crate::schemas::model_descriptor::ModelDescriptor;
use crate::schemas::model_id::ModelId;
use crate::schemas::notification::{
    Notification, NotificationKind, NotificationSeverity, NotificationStatus,
};
use crate::schemas::prompt_shape::PromptShape;
use crate::schemas::reply_protocol::ReplyProtocol;
use crate::schemas::review_evidence::ReviewEvidence;
use crate::schemas::review_request::ReviewRequest;
use crate::schemas::role_decision::RoleDecision;
use crate::schemas::role_reason::RoleReason;
use crate::schemas::route_reason::RouteReason;
use crate::schemas::scope_kind::ScopeKind;
use crate::schemas::selection_event::SelectionEvent;
use crate::schemas::selection_stage::SelectionStage;
use crate::schemas::selection_state::SelectionState;
use crate::schemas::smart_auto_decision::SmartAutoDecision;
use crate::schemas::smart_auto_headers::SmartAutoHeaders;
use crate::schemas::smart_auto_policy::SmartAutoPolicy;
use crate::schemas::smart_auto_tier::SmartAutoTier;
use crate::schemas::stage_error::StageError;
use crate::schemas::stage_reply::StageReply;
use crate::schemas::turn_signals::TurnSignals;
use crate::schemas::upstream_model::UpstreamModel;
use crate::schemas::work_role::WorkRole;
use crate::services::anthropic;
use crate::services::anthropic::native_reply::NativeReplyRepair;
use crate::services::anthropic::responses_stream::ResponsesStream;
use crate::services::apm;
use crate::services::attempt_outcomes::{classify_test_output, last_tool_result_text};
use crate::services::body_transform::BodyTransform;
use crate::services::buffered_reply_stream::BufferedReplyStream;
use crate::services::cache_warning;
use crate::services::copilot_auto::{
    AutoInput, AutoTier, AutoUpstream, CHAT_ENDPOINT, MESSAGES_ENDPOINT, RESPONSES_ENDPOINT,
    bare_path, estimated_prompt_tokens, estimated_text_tokens,
};
use crate::services::copilot_auto_decisions::{AutoDecision, TieredDecision};
use crate::services::copilot_betas;
use crate::services::copilot_body_fields::BodyField;
use crate::services::copilot_headers::{HEADER_X_INITIATOR, INITIATOR_AGENT};
use crate::services::data_policy::DataPolicy;
use crate::services::extension_phases;
use crate::services::fallback::{
    RetryPolicy, chain_deadline, fallback_chain, per_attempt_timeout_ms, retain_eligible, shorter,
};
use crate::services::first_event::{FirstEventCheck, first_event};
use crate::services::harness::client_signature;
use crate::services::keep_warm::{
    ApiShape, KeepWarm, KeepWarmLease, PingPlan, PingTarget, SkipEvent, SkipReason,
};
use crate::services::local_serving::pool::{Lease, LocalPool};
use crate::services::local_serving::watchdog::{StreamWatchdog, stall_event};
use crate::services::local_tuner::prefill::timeout_budget_ms;
use crate::services::media_fallback;
use crate::services::message_fields::MessageFields;
use crate::services::model_health::FailureKind;
use crate::services::multipart_model;
use crate::services::output_cap::OutputCaps;
use crate::services::pricing::split_inclusive_input;
use crate::services::prompt_cache::{self, CacheHint};
use crate::services::rate_limit::{CooldownHint, CooldownScope, HINT_CAP, reset_after};
use crate::services::request_images::request_has_image;
use crate::services::responses_chat::{self, ChatStream};
use crate::services::responses_item_ids::ResponsesItemIds;
use crate::services::review_graph::ReviewGraph;
use crate::services::review_orchestrator::ReviewOrchestrator;
use crate::services::send_error;
use crate::services::session_source;
use crate::services::smart_auto_effort::SmartAutoEffort;
use crate::services::smart_auto_live::SmartAutoLive;
use crate::services::smart_auto_pool::SmartAutoPool;
use crate::services::smart_auto_router::SmartAutoRouter;
use crate::services::smart_auto_rules::LoadedRules;
use crate::services::smart_auto_suitability::SmartAutoSuitability;
use crate::services::split_choices::SplitChoices;
use crate::services::stage_client::StageClient;
use crate::services::stats::{RequestOutcome, ScrapedUsage, scrape_stream_usage, scrape_usage};
use crate::services::store::now_ms;
use crate::services::tool_names::NameMap;
use crate::services::transforms::{self, RouteKind, TransformPlan};
use crate::services::upstream_auth;
use crate::services::upstream_reply::rebuilt_response;
use crate::utils::headers::{filter_request_headers, filter_response_headers};

/// The chat-completions path, the only endpoint the thinking-binding recovery applies to.
const UPSTREAM_CHAT_COMPLETIONS: &str = "/chat/completions";
const NATIVE_COUNT_TOKENS_PATH: &str = "/v1/messages/count_tokens";
const HEADER_ANTHROPIC_VERSION: &str = "anthropic-version";
/// A Copilot "Extra inputs are not permitted" rejection is a short JSON error.
const MAX_REJECTION_BYTES: u64 = 64 * 1024;
const DEFAULT_ANTHROPIC_VERSION: &str = "2023-06-01";
const HEADER_COPILOT_SESSION_TOKEN: &str = "copilot-session-token";
const HEADER_TRACEPARENT: &str = "traceparent";
const HEADER_TASK_ID: &str = "x-llm-hub-task";
const TASK_ID_MAX_LEN: usize = 128;
const IDENTITY_ENCODING: &str = "identity";
/// Copilot's Claude model ids, as sent upstream.
const CLAUDE_MODEL_PREFIX: &str = "claude";
/// First bytes of each response kept for usage that only the opening event reports.
const USAGE_SCRAPE_HEAD_BYTES: usize = 16 * 1024;
/// Bytes kept of one dispatch's prompt and of its answer for the Smart Auto trace. Each is cut at this length.
const CAPTURE_TEXT_BYTES: usize = 256 * 1024;
/// The client-facing chat route that review stages call on a concrete model.
const STAGE_CHAT_PATH: &str = "/v1/chat/completions";
/// The text an upstream 500 carries when the model refuses image input.
const IMAGE_INPUT_REJECTION: &str = "image input is not supported";
/// Copilot's 400 for an endpoint the model does not serve, e.g. chat-completions on a Responses-only model.
const NO_ENDPOINT_REFUSAL: &str = "no model endpoints available given user constraints";
/// The client path of a media fallback caption call, the only media call that sends an image.
const MEDIA_CAPTION_PATH: &str = "/v1/chat/completions";
/// The rule name a prefill guard event carries, so mutes and the inbox dedupe can match it.
const PREFILL_GUARD_RULE: &str = "prefill_guard";
/// The path a local model process serves its OpenAI-compatible API under.
const LOCAL_API_ROOT: &str = "/v1";
/// The `error.type` of a 503 for a local model that found no room in the memory budget.
const LOCAL_NO_ROOM_ERROR: &str = "upstream_error";
const JSON_CONTENT_TYPE: &str = "application/json";
/// The glob that matches every model of a profile.
const EVERY_MODEL_GLOB: &str = "*";
static NO_BODY: Value = Value::Null;

#[derive(Clone, Debug, Default)]
struct RequestMetadata {
    traceparent: Option<String>,
    task_id: Option<String>,
}

/// The status codes that count as a success for Smart Auto affinity.
const SUCCESS_STATUS_RANGE: std::ops::Range<u16> = 200..300;

fn outcome_provider_fields(
    state: &AppState,
    profile: &str,
) -> (Option<String>, Option<String>, Option<String>) {
    state
        .config()
        .profile(profile)
        .map_or((None, None, None), |profile| {
            (
                Some(profile.data_policy.as_str().to_owned()),
                profile.provider.clone(),
                profile.peer.as_ref().map(|_| "peer".to_owned()),
            )
        })
}

/// Catch-all /v1/* passthrough with header-driven fallbacks.
pub async fn proxy(State(state): State<AppState>, req: Request) -> Result<Response, AppError> {
    let (parts, body) = req.into_parts();
    if let Some(refused) =
        oversized_body_response(&parts.headers, state.config().max_request_body_bytes)
    {
        return Ok(refused);
    }
    let path_and_query = parts.uri.path_and_query().map_or_else(
        || parts.uri.path().to_string(),
        |pq| pq.as_str().to_string(),
    );

    let is_multipart = header_value(&parts.headers, "content-type").starts_with("multipart/");
    let max_replay = if is_multipart {
        state.config().max_replay_bytes.max(MAX_MULTIPART_BYTES)
    } else {
        state.config().max_replay_bytes
    };
    let (buffered, overflow_stream) = read_body_capped(body, max_replay).await?;

    match overflow_stream {
        // The model field can only be rewritten in a buffered body.
        Some(_) if is_multipart => Err(AppError::BadRequest(format!(
            "multipart body exceeds {max_replay} bytes"
        ))),
        // Over the replay cap: stream straight through, fallbacks disabled.
        Some(rest) => {
            let changed =
                headers_only_request_phase(&state, &parts.method, &path_and_query, &parts.headers)
                    .await?;
            let headers = changed.as_ref().unwrap_or(&parts.headers);
            let session_headers = session_source::with_fallback(headers, None);
            passthrough_oversized(
                &state,
                parts.method,
                &path_and_query,
                session_headers.as_ref().unwrap_or(headers),
                buffered,
                rest,
            )
            .await
        }
        None => {
            attempt_loop(
                &state,
                parts.method,
                &path_and_query,
                &parts.headers,
                buffered,
                RouteKind::OpenAi,
            )
            .await
        }
    }
}

/// The `request` phase for a request whose body the hub does not buffer. Extensions see the
/// headers and an empty body, so a rule on `model` or `stream` does not match it.
async fn headers_only_request_phase(
    state: &AppState,
    method: &Method,
    path: &str,
    headers: &HeaderMap,
) -> Result<Option<HeaderMap>, AppError> {
    let mut ext_state = Extensions::new();
    let (changed, _) = extension_phases::request_phase(
        &state.extensions(),
        method,
        path,
        headers,
        Bytes::new(),
        &mut ext_state,
    )
    .await?;
    Ok(changed)
}

/// GET /v1/models/{id...} — routes by the id's first segment.
#[utoipa::path(get, path = "/v1/models/{id}", tag = "models", summary = "Get one model", params(("id" = String, Path, description = "Model id, <profile>/<model>")), responses((status = 200, description = "The model descriptor", body = Object), (status = 400, description = "Invalid request.", body = ErrorBody), (status = 404, description = "Not found.", body = ErrorBody), (status = 401, description = "Missing or invalid hub key.", body = ErrorBody)))]
pub async fn get_model_by_id(
    State(state): State<AppState>,
    req: Request,
) -> Result<Response, AppError> {
    let (parts, _) = req.into_parts();
    let path = parts.uri.path().trim_start_matches("/v1/models/");
    let resolved = state.resolve_alias(path).unwrap_or_else(|| path.to_owned());
    let id = ModelId::parse(&resolved).ok_or_else(|| {
        AppError::BadRequest(format!(
            "model id must be <profile>/<model> or an alias from /v1/models, got: {path}"
        ))
    })?;
    if state.config().excludes_qualified(&id.qualified()) {
        return Err(AppError::NotFound(format!(
            "model \"{resolved}\" is excluded"
        )));
    }
    let target = format!("/v1/models/{}", id.model);
    let changed =
        headers_only_request_phase(&state, &Method::GET, parts.uri.path(), &parts.headers).await?;
    let headers = changed.as_ref().unwrap_or(&parts.headers);
    let session_headers = session_source::with_fallback(headers, None);
    attempt_single(
        &state,
        Method::GET,
        &target,
        session_headers.as_ref().unwrap_or(headers),
        Bytes::new(),
        &id,
        None,
    )
    .await
}

/// The single fallback loop, shared by every client-facing API shape.
/// `route` decides two things and nothing else: whether the body is translated
/// from Anthropic Messages on the way in, and whether the winning response is
/// translated back on the way out.
///
/// # Errors
/// `AppError::BadRequest` when the body carries no usable `model` (or, on the
/// Anthropic route, fails translation); `AppError::UpstreamUnavailable` when
/// every attempt in the chain fails to produce a response.
#[allow(
    clippy::too_many_lines,
    reason = "The attempt state machine reads top to bottom; splitting it would thread the same loop state through helpers"
)]
pub(crate) async fn attempt_loop(
    state: &AppState,
    method: Method,
    path_and_query: &str,
    headers: &HeaderMap,
    body: Bytes,
    route: RouteKind,
) -> Result<Response, AppError> {
    let apm_sink = state.apm();
    if apm_sink.is_none() {
        return Box::pin(attempt_loop_inner(
            state,
            method,
            path_and_query,
            headers,
            body,
            route,
        ))
        .await;
    }
    let parent = headers
        .get(HEADER_TRACEPARENT)
        .and_then(|v| v.to_str().ok());
    let ctx = apm::SpanCtx::child_of(parent).with_sink(apm_sink);
    let started = Instant::now();
    let result = apm::scope(
        ctx.clone(),
        Box::pin(attempt_loop_inner(
            state,
            method,
            path_and_query,
            headers,
            body,
            route,
        )),
    )
    .await;
    let outcome = match &result {
        Ok(response) if response.extensions().get::<DeferredRouteSpan>().is_some() => {
            return result;
        }
        Ok(response) => response
            .extensions()
            .get::<apm::Outcome>()
            .copied()
            .unwrap_or_else(|| apm::Outcome::from_status(response.status().as_u16())),
        Err(error) => apm::Outcome::from_response(error.status().as_u16(), Some(&error.message())),
    };
    apm::finish(ctx, apm::OP_ROUTE, outcome, "unknown", started);
    result
}

#[allow(
    clippy::too_many_lines,
    reason = "The attempt loop is one ordered pass over the fallback chain, unchanged by the telemetry wrapper"
)]
async fn attempt_loop_inner(
    state: &AppState,
    method: Method,
    path_and_query: &str,
    headers: &HeaderMap,
    body: Bytes,
    route: RouteKind,
) -> Result<Response, AppError> {
    let received = Instant::now();
    let extensions = state.extensions();
    let mut ext_state = Extensions::new();
    let (changed_headers, body) = extension_phases::request_phase(
        &extensions,
        &method,
        path_and_query,
        headers,
        body,
        &mut ext_state,
    )
    .await?;
    let headers = changed_headers.as_ref().unwrap_or(headers);
    let config = state.config();
    let (mut bodies, requested_id) =
        AttemptBodies::prepare(state, path_and_query, headers, &body, route)?;
    let session_headers = session_source::with_fallback(headers, bodies.client_body());
    let headers = session_headers.as_ref().map_or(headers, |changed| {
        bodies.set_session_header(changed);
        changed
    });

    let free_group = requested_id.profile == "free";
    let requested_is_hub = requested_id.profile == HubSelector::NAMESPACE;
    let fallbacks = fallback_chain(headers, &config.default_fallbacks);
    let (primary_id, fallbacks, smart) =
        match resolve_hub(state, &config, headers, &bodies, &requested_id, fallbacks)? {
            HubResolution::Concrete {
                primary,
                fallbacks,
                plan,
            } => (primary, fallbacks, Some(plan)),
            HubResolution::Resolved { primary, fallbacks } => (primary, fallbacks, None),
            HubResolution::NotHub(fallbacks) => (
                declared_window(state, &config, headers, requested_id),
                fallbacks,
                None,
            ),
        };

    let mut chain: Vec<ModelId> = vec![primary_id];
    // Only a Smart Auto pool with the profile filters off may add a filtered model.
    let admits_filtered = smart.as_ref().is_some_and(|plan| plan.admits_filtered);
    for fallback in fallbacks {
        let resolved = state.resolve_alias(&fallback).unwrap_or(fallback);
        if let Some(id) = ModelId::parse(&resolved)
            .filter(|id| admits_filtered || !config.excludes_qualified(&id.qualified()))
        {
            chain.push(id);
        }
    }
    let input = bodies.auto_input();
    let needs = RequestNeeds {
        path: path_and_query,
        input,
        prompt_tokens: estimated_prompt_tokens(input.0, input.1, bodies.original.len()),
    };
    validate_peer_chain(&config, &chain, headers)?;
    let chain = filter_data_policy(state, &config, chain, headers)?;
    let chain = servable_chain(state, &config, chain, &needs)?;
    // Media fallback scans the parsed body once per request, and only when it is on.
    let media_fallback = config.media_fallback.active()
        && media_fallback::request_has_media(needs.input.0, needs.input.1);

    let client_path = bare_path(path_and_query);
    if client_path == NATIVE_COUNT_TOKENS_PATH && !serves_native_count_tokens(state, &chain[0]) {
        return Ok(local_count_tokens(bodies.original.len()));
    }
    let client = client_signature(headers);
    let session_id = claude_code_session_id(headers);
    let metadata = RequestMetadata {
        traceparent: traceparent(headers),
        task_id: task_id(headers),
    };
    // The Smart Auto template already holds the worker key of the caller's worker id, else its session.
    let worker = smart
        .as_ref()
        .and_then(|plan| plan.template.worker.clone())
        .or_else(|| worker_key(state, headers));
    let hub_chain = free_group || requested_is_hub;
    let retry_policy = if free_group {
        RetryPolicy::from_headers(headers).with_model_gone()
    } else {
        RetryPolicy::from_headers(headers)
    };
    let retry_policy = if hub_chain {
        retry_policy.with_rate_limit().with_model_access()
    } else {
        retry_policy
    };
    // The raw client body, kept only for the prompt shape row of a Messages or chat-completions request.
    let shape_body = records_prompt_shape(bodies.route, client_path).then(|| body.clone());
    let attempt_timeout = per_attempt_timeout_ms(headers).map(Duration::from_millis);
    let deadline_limit = chain_deadline(headers, config.deadline);
    let deadline = deadline_limit.map(|limit| received + limit);
    let client_streams = bodies
        .client_body()
        .and_then(|body| body.get("stream"))
        .and_then(Value::as_bool)
        .unwrap_or(false);

    let mut attempts_trail: Vec<String> = Vec::new();
    let last_index = chain.len() - 1;
    // The selection template of the routed request. Every dispatch in the chain shares it.
    let mut routed = smart.as_ref().map(|plan| plan.template.clone());
    let mut retried_local_before_first_byte = false;

    // A learned endpoint refusal sets `next` back to the same model, which is then routed again.
    let mut next = 0;
    while let Some(requested) = chain.get(next) {
        let index = next;
        next += 1;
        if let (Some(limit), Some(ends)) = (deadline_limit, deadline)
            && Instant::now() >= ends
        {
            return Err(deadline_exceeded(limit, &attempts_trail, &chain[index..]));
        }
        let auto = resolve_auto(state, &bodies, requested).await;
        if let Some(pick) = &auto {
            routed = Some(pick.template.clone());
        }
        let model_id = auto.as_ref().map_or(requested, |pick| &pick.model_id);
        if let Some(message) = state.cutoffs().message(&model_id.profile) {
            return Err(AppError::Rejected(
                StatusCode::SERVICE_UNAVAILABLE,
                message.to_owned(),
            ));
        }
        let routed_by = routed_by_label(auto.is_some(), smart.as_ref().map(|plan| plan.tier));
        let qualified = model_id.qualified();
        let (gate_wait, approved_key) = quota_gate(
            state,
            model_id,
            &bodies,
            index < last_index,
            &mut attempts_trail,
        );
        if let Some(wait) = gate_wait {
            if wait.is_zero() {
                continue;
            }
            let wait = shorter(
                Some(wait),
                deadline.map(|ends| ends.saturating_duration_since(Instant::now())),
            )
            .unwrap_or(wait);
            tokio::time::sleep(wait).await;
            if let (Some(limit), Some(ends)) = (deadline_limit, deadline)
                && Instant::now() >= ends
            {
                return Err(deadline_exceeded(limit, &attempts_trail, &chain[index..]));
            }
        }
        let attempt_headers: Option<HeaderMap>;
        let mut attempt = bodies
            .for_model(state, model_id)
            .map_err(AppError::BadRequest)?;
        let effort = match (&smart, &auto) {
            (Some(plan), _) => plan.effort_for(state, model_id),
            (None, Some(pick)) => pick.effort,
            (None, None) => None,
        };
        if let Some(level) = effort {
            let body = std::mem::take(&mut attempt.body);
            attempt.body =
                SmartAutoEffort::apply_to_bytes(bare_path(attempt.path.as_str()), body, level);
        }
        // Selected is recorded before the dispatch, so the current selection shows it while the call is in flight.
        let selection = routed.as_ref().map(|template| {
            let event = selected_event(state, template, model_id, effort);
            state.selection_log().record(event.clone());
            event
        });
        if let Some(event) = &selection {
            save_prompt(state, event, &attempt.body);
        }
        let reviewing = smart
            .as_ref()
            .filter(|plan| plan.review.is_some() && review_applies(&attempt));
        if reviewing.is_some() {
            let body = std::mem::take(&mut attempt.body);
            attempt.body = non_streaming(body);
        }
        // The built-in media fallback runs first in the attempt phase, so extensions see the text.
        let text_only = media_fallback
            && media_fallback::targets_text_only(state, &config.media_fallback, model_id);
        if text_only {
            let body = std::mem::take(&mut attempt.body);
            attempt.body = media_fallback::convert(state, attempt.path.as_str(), body).await;
        }
        // Smart Auto avoids a broken model itself, so only a named model is warned about.
        let broken_cache = smart.is_none() && cache_warning::check(state, &qualified);
        if broken_cache && config.cache_warning_prompt {
            let body = std::mem::take(&mut attempt.body);
            attempt.body = cache_warning::add_prompt_line(attempt.path.as_str(), body);
        }
        clamp_known_output_cap(state, model_id, &mut attempt);
        strip_refused_fields(state, model_id, &mut attempt);
        let target = AttemptTarget {
            profile: &model_id.profile,
            model: &qualified,
            api: Api::from_path(path_and_query),
            client_path: path_and_query,
            upstream_path: attempt.path.as_str(),
            data_policy: state.config().profile(&model_id.profile).map_or_else(
                Default::default,
                |profile| {
                    if profile.peer.is_some() {
                        state
                            .peer_policy(&profile.name, &model_id.model)
                            .unwrap_or(DataPolicy::MayTrain)
                    } else {
                        profile.data_policy
                    }
                },
            ),
        };
        let (changed, body) = match extension_phases::attempt_phase(
            &extensions,
            target,
            attempt.headers,
            std::mem::take(&mut attempt.body),
            &mut ext_state,
        )
        .await
        {
            Ok(phased) => phased,
            Err(rejection) => {
                if let Some(event) = &selection {
                    record_transition(state, event, SelectionState::Rejected, None);
                }
                return Err(rejection);
            }
        };
        attempt.body = body;
        attempt_headers = changed;
        if let Some(changed) = &attempt_headers {
            attempt.headers = changed;
        }
        let started = Instant::now();
        let session_token = auto.as_ref().and_then(|pick| pick.session_token.as_deref());
        // A caller's own timeout header wins. Otherwise only a streamed Smart Auto attempt on a
        // remote profile gets the short first-byte limit: a buffered answer or a local model
        // that is still loading is slow for good reasons.
        let first_byte = if attempt_timeout.is_none()
            && state
                .config()
                .profile(&model_id.profile)
                .is_some_and(|profile| profile.local.is_some())
        {
            let prompt_tokens = estimated_prompt_tokens(
                bodies.auto_input().0,
                bodies.auto_input().1,
                bodies.original.len(),
            );
            state
                .local_tuner()
                .prefill_budget(&model_id.qualified(), prompt_tokens)
                .map(|estimate_ms| {
                    timeout_budget_ms(
                        estimate_ms,
                        state
                            .config()
                            .profile(&model_id.profile)
                            .and_then(|profile| profile.tuner.prefill_guard),
                    )
                })
                .map(Duration::from_millis)
        } else {
            (attempt_timeout.is_none() && smart.is_some() && client_streams)
                .then_some(())
                .filter(|()| reviewing.is_none())
                .and_then(|()| {
                    let prompt_tokens = estimated_prompt_tokens(
                        bodies.auto_input().0,
                        bodies.auto_input().1,
                        bodies.original.len(),
                    );
                    first_byte_limit(&state.config(), &model_id.profile, prompt_tokens)
                })
        };
        let attempt_started = Instant::now();
        let sender = AttemptSender::for_attempt(
            state,
            &method,
            &attempt,
            model_id,
            attempt_timeout.or(first_byte),
            session_token,
        )
        .with_deadline(deadline)
        .with_key(approved_key);
        let mut sent = sender.send(attempt.body.clone()).await;
        if media_fallback && !text_only {
            sent = resend_as_text(state, model_id, &sender, &mut attempt, sent).await;
        }
        // A newly refused endpoint is learned. The same model is routed again only when another
        // endpoint remains, otherwise its 400 moves on to the next model or to the client.
        let (sent, refused) =
            learn_refused_endpoint(state, model_id, sent, attempt.path.as_str()).await;
        let sent = retry_with_output_cap(state, model_id, &sender, &mut attempt, sent).await;
        let sent = retry_without_refused_field(state, model_id, &sender, &mut attempt, sent).await;
        if refused && routes_elsewhere(&bodies, state, model_id, &attempt) {
            if let Some(event) = &selection {
                record_transition(state, event, SelectionState::Rejected, None);
            }
            next = index;
            continue;
        }
        let mut keep_warm = keep_warm_lease(state, &attempt, model_id, worker.as_deref());

        let (result, retried_body) = match sent {
            Ok(response) if attempt.native_messages => {
                let rephase = AttemptRephase {
                    extensions: &extensions,
                    target,
                    headers: attempt.headers,
                };
                match retry_without_rejected_fields(
                    &bodies,
                    &sender,
                    response,
                    rephase,
                    &mut ext_state,
                )
                .await
                {
                    Ok((response, retried)) => (Ok(response), retried),
                    Err(reason) => (Err(reason), None),
                }
            }
            Ok(response) => (Ok(attempt.reply_rewrite.apply(response).await), None),
            other => (other, None),
        };
        // A fallback that remains needs the first event before the client gets anything, so an
        // empty or broken success can still move on. Without one, only a time limit applies.
        let has_next = index < last_index;
        let result = match result {
            Ok(response)
                if SUCCESS_STATUS_RANGE.contains(&response.status().as_u16())
                    && (has_next || first_byte.is_some() || deadline.is_some()) =>
            {
                let limit = shorter(
                    first_byte.map(|limit| limit.saturating_sub(started.elapsed())),
                    deadline.map(|ends| ends.saturating_duration_since(Instant::now())),
                );
                let check = FirstEventCheck {
                    limit,
                    judge: has_next,
                };
                first_event(response, check).await
            }
            other => other,
        };
        note_attempt_health(state, model_id, client_path, &result);

        match result {
            Ok(response) => {
                let target = ResponseTarget {
                    profile: &model_id.profile,
                    model: &qualified,
                    api: Api::from_path(path_and_query),
                    client_path,
                    copilot: is_copilot_profile(state, model_id),
                    last_attempt: index == last_index,
                };
                let (response, flow, client_changes) =
                    extension_phases::response_phase(&extensions, target, response, &mut ext_state)
                        .await;
                let served_key = response.extensions().get::<ServedKey>().copied();
                let note = ext_state.remove::<AttemptNote>();
                if ext_state.remove::<TokenLimitFallback>().is_some() {
                    state.output_caps().count_fell_back();
                }
                if let Some(note) = ext_state.remove::<crate::services::quota::QuotaNote>() {
                    let (profile, model, now) = (
                        &model_id.profile,
                        &model_id.model,
                        crate::services::store::now_ms(),
                    );
                    match served_key {
                        Some(ServedKey(key)) => state
                            .quota()
                            .observe_window_for_key(profile, key, model, note.0, now),
                        None => state.quota().observe_window(profile, model, note.0, now),
                    }
                }
                if let Some(hint) = ext_state.remove::<CooldownHint>() {
                    apply_cooldown_hint(state, &config, model_id, client_path, hint);
                }
                let client_changes = if attempt.route == RouteKind::Anthropic {
                    client_changes.without_body()
                } else {
                    client_changes
                };
                let request_state = (!ext_state.is_empty()).then(|| Arc::new(ext_state.clone()));
                let status = response.status().as_u16();
                attempts_trail.push(format!("{}={status}", model_id.qualified()));
                let retry =
                    flow == ResponseFlow::RetryNext || retry_policy.should_retry_status(status);
                let final_attempt = index == last_index || !retry;
                let succeeded = final_attempt && SUCCESS_STATUS_RANGE.contains(&status);
                let transition = selection.as_ref().map(|event| {
                    let next = if succeeded {
                        SelectionState::Started
                    } else {
                        SelectionState::Rejected
                    };
                    record_transition(state, event, next, Some(status))
                });
                if final_attempt {
                    if succeeded {
                        observe_warm_prefix(state, &config, model_id, &needs);
                    }
                    let commit = smart
                        .as_ref()
                        .and_then(|plan| plan.commit(status, model_id));
                    let stream_lease = keep_warm.take().filter(|_| succeeded).map(|mut lease| {
                        let accepted = retried_body.unwrap_or_else(|| attempt.body.clone());
                        if let Some(target) = keep_warm_target(&attempt) {
                            lease.record_stream(accepted, model_id.clone(), started, target);
                        }
                        lease
                    });
                    let mut out = match reviewing.filter(|_| succeeded) {
                        Some(plan) => {
                            let mut stream_lease = stream_lease;
                            if let Some(lease) = stream_lease.as_mut() {
                                lease.not_kept(SkipReason::NotKeptReviewPath);
                            }
                            review_deliver(
                                state,
                                response,
                                model_id,
                                &attempts_trail,
                                started,
                                bodies.route,
                                plan,
                                client_streams,
                                client,
                                worker,
                                session_id.clone(),
                                commit,
                                transition.filter(|_| succeeded),
                                routed_by.clone(),
                                request_state.clone(),
                                metadata.clone(),
                            )
                            .await?
                        }
                        None => {
                            deliver(
                                state,
                                response,
                                model_id,
                                &attempts_trail,
                                started,
                                &attempt,
                                client_path,
                                client,
                                worker,
                                session_id.clone(),
                                commit,
                                transition.filter(|_| succeeded),
                                shape_body.clone(),
                                routed_by.clone(),
                                stream_lease,
                                request_state.clone(),
                                metadata.clone(),
                            )
                            .await
                        }
                    };
                    out = client_changes.apply(out).await;
                    if broken_cache {
                        insert_header(
                            out.headers_mut(),
                            cache_warning::HEADER,
                            &cache_warning::header_value(&qualified),
                        );
                    }
                    if let Some(pick) = &auto {
                        insert_header(out.headers_mut(), HEADER_AUTO_PICK, &pick.pick);
                        insert_header(out.headers_mut(), HEADER_AUTO_REASON, &pick.reason);
                        insert_header(out.headers_mut(), HEADER_AUTO_TIER, pick.tier.as_str());
                    }
                    if let Some(plan) = &smart {
                        let headers = out.headers_mut();
                        insert_header(headers, SmartAutoHeaders::TIER, plan.tier.as_str());
                        insert_header(headers, SmartAutoHeaders::ROLE, plan.role.as_str());
                        insert_header(headers, SmartAutoHeaders::REASON, plan.reason.as_str());
                        if let Some(level) = effort {
                            insert_header(headers, SmartAutoHeaders::EFFORT, level.as_str());
                        }
                    }
                    return Ok(out);
                }
                let rejected_model = rejected_limit_model(
                    state,
                    response.status(),
                    response.headers(),
                    model_id,
                    attempt.path.as_str(),
                );
                if rejected_model.is_some() || status == StatusCode::INTERNAL_SERVER_ERROR.as_u16()
                {
                    let (body, _) =
                        read_upstream_capped(response, MAX_TRANSFORM_BUFFER_BYTES).await;
                    learn_image_refusal(state, model_id, status, &body);
                    if let Some(upstream) = &rejected_model {
                        state.learn_rejected_prompt_limit(&model_id.profile, upstream, &body);
                    }
                }
                // The discarded attempt still cost a provider call: record it here, since no stream ends for it.
                if let Some(route) = apm::current() {
                    apm::finish(
                        route.child(),
                        apm::OP_PROVIDER,
                        apm::Outcome::from_response(
                            status,
                            note.as_ref().map(|value| value.0.as_str()),
                        ),
                        &model_id.qualified(),
                        attempt_started,
                    );
                }
                tracing::warn!(
                    model = %model_id.qualified(),
                    status,
                    request_bytes = attempt.body.len(),
                    "attempt rejected, retried on the next fallback"
                );
                record_failure(
                    state,
                    model_id,
                    status,
                    started,
                    note.map_or_else(
                        || format!("HTTP {status}; retried on the next fallback"),
                        |AttemptNote(why)| {
                            format!("HTTP {status} ({why}); retried on the next fallback")
                        },
                    ),
                    client.clone(),
                    worker.clone(),
                    session_id.clone(),
                    routed_by.clone(),
                    metadata.clone(),
                    selection.as_ref(),
                    LogPaths {
                        client: client_path,
                        upstream: attempt.path.as_str(),
                    },
                    request_state.as_ref(),
                );
            }
            Err(reason) => {
                if let Some(event) = &selection {
                    record_transition(state, event, SelectionState::Rejected, None);
                }
                attempts_trail.push(format!("{}={reason}", model_id.qualified()));
                let local_timeout = is_timeout_reason(&reason)
                    && state
                        .config()
                        .profile(&model_id.profile)
                        .is_some_and(|profile| profile.local.is_some());
                record_failure(
                    state,
                    model_id,
                    0,
                    started,
                    reason,
                    client.clone(),
                    worker.clone(),
                    session_id.clone(),
                    routed_by.clone(),
                    metadata.clone(),
                    selection.as_ref(),
                    LogPaths {
                        client: client_path,
                        upstream: attempt.path.as_str(),
                    },
                    (!ext_state.is_empty())
                        .then(|| Arc::new(ext_state.clone()))
                        .as_ref(),
                );
                if local_timeout && !retried_local_before_first_byte {
                    retried_local_before_first_byte = true;
                    state
                        .local_pool()
                        .restart(&model_id.profile, &model_id.model)
                        .await;
                    next = index;
                    continue;
                }
                if index == last_index {
                    if let (Some(limit), Some(ends)) = (deadline_limit, deadline)
                        && Instant::now() >= ends
                    {
                        return Err(deadline_exceeded(limit, &attempts_trail, &[]));
                    }
                    return Err(AppError::UpstreamUnavailable(format!(
                        "all attempts failed: {}",
                        attempts_trail.join(", ")
                    )));
                }
            }
        }
    }
    unreachable!("attempt loop always returns on the last attempt");
}

fn is_timeout_reason(reason: &str) -> bool {
    reason == "timeout" || reason.starts_with("timeout:")
}

/// The 504 of a chain whose deadline passed: the attempts made and the models it skipped.
fn deadline_exceeded(limit: Duration, tried: &[String], skipped: &[ModelId]) -> AppError {
    let tried = if tried.is_empty() {
        "none".to_owned()
    } else {
        tried.join(", ")
    };
    let mut message = format!(
        "the fallback deadline of {} ms passed; attempts: {tried}",
        limit.as_millis()
    );
    if !skipped.is_empty() {
        let skipped: Vec<String> = skipped.iter().map(ModelId::qualified).collect();
        message.push_str("; skipped: ");
        message.push_str(&skipped.join(", "));
    }
    AppError::DeadlineExceeded(message)
}

/// Applies a cooldown a built-in read from an error body. A profile-wide one uses an upstream
/// reset first, then the profile setting, then the global setting.
fn apply_cooldown_hint(
    state: &AppState,
    config: &HubConfig,
    model_id: &ModelId,
    endpoint: &str,
    hint: CooldownHint,
) {
    let (health, now) = (state.model_health(), Instant::now());
    match hint.scope {
        CooldownScope::Profile => {
            let profile_wait = config
                .profile(&model_id.profile)
                .map_or(config.quota_cooldown, |profile| profile.quota_cooldown);
            if let Some(wait) = hint.wait.map(|wait| wait.min(HINT_CAP)).or(profile_wait) {
                tracing::warn!(profile = %model_id.profile, wait_s = wait.as_secs(), reason = %hint.reason, "profile cooled");
                health.cool_profile(&model_id.profile, wait, hint.reason, now);
            }
        }
        CooldownScope::Model => {
            if let Some(wait) = hint.wait {
                health.set_cooldown(&model_id.qualified(), endpoint, wait, hint.reason, now);
            }
        }
    }
}

/// Statuses that close one model to this key (sign in required, not in this plan, not found).
const CLOSED_MODEL_STATUSES: [u16; 3] = [401, 403, 404];
/// How long Smart Auto and the groups skip a model that answered a [`CLOSED_MODEL_STATUSES`] status.
const CLOSED_MODEL_COOLDOWN: Duration = Duration::from_mins(30);

/// Feeds one attempt's result into the model health record: an answer clears the model, a
/// timeout, a transport error or a model-side status cools it. Request-side statuses change nothing.
fn note_attempt_health(
    state: &AppState,
    model_id: &ModelId,
    endpoint: &str,
    result: &Result<reqwest::Response, String>,
) {
    let (model, now) = (model_id.qualified(), Instant::now());
    let health = state.model_health();
    match result {
        Ok(response) => {
            let status = response.status().as_u16();
            if SUCCESS_STATUS_RANGE.contains(&status) {
                // A success status only opens the answer; the terminal outcome decides health.
            } else if CLOSED_MODEL_STATUSES.contains(&status) {
                let reason = format!("HTTP {status}: model not available to this key");
                let kind = FailureKind::Status(status);
                health.record_failure_until(
                    &model,
                    endpoint,
                    kind,
                    CLOSED_MODEL_COOLDOWN,
                    reason,
                    now,
                );
            } else if let Some(kind) = FailureKind::from_status(status) {
                let hinted = matches!(status, 429 | 503)
                    .then(|| reset_after(response.headers(), unix_ms_now()))
                    .flatten();
                match hinted {
                    Some((wait, source)) => {
                        let reason = format!("HTTP {status}: {source} {} s", wait.as_secs());
                        health.record_failure_until(&model, endpoint, kind, wait, reason, now);
                    }
                    None => health.record_failure(&model, endpoint, kind, now),
                }
            }
        }
        Err(reason) => {
            health.record_failure(&model, endpoint, FailureKind::from_reason(reason), now);
        }
    }
}

/// Finalizes model health from how a success-status answer ended. A complete body clears the
/// model, a failed upstream read cools it, and a hub cutoff or a caller that left changes nothing.
fn note_terminal_health(
    state: &AppState,
    model_id: &ModelId,
    endpoint: &str,
    status: u16,
    upstream_end: UpstreamEnd,
) {
    if !SUCCESS_STATUS_RANGE.contains(&status) {
        return;
    }
    let (model, now) = (model_id.qualified(), Instant::now());
    let health = state.model_health();
    match upstream_end {
        UpstreamEnd::Complete => health.record_success(&model, endpoint, now),
        UpstreamEnd::Error => health.record_failure(&model, endpoint, FailureKind::Transport, now),
        UpstreamEnd::Open | UpstreamEnd::Cutoff => {}
    }
}

fn unix_ms_now() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |since| {
            i64::try_from(since.as_millis()).unwrap_or(i64::MAX)
        })
}

/// How many next-best pool models a Smart Auto request may try after its explicit fallbacks.
/// Each hung attempt costs up to the first-byte limit, so this also bounds the worst wait.
const IMPLICIT_FALLBACKS: usize = 2;

/// `routed_by` of a request the client pinned to one concrete model.
const ROUTED_BY_PINNED: &str = "pinned";
/// `routed_by` of a request that Copilot Auto picked.
const ROUTED_BY_COPILOT_AUTO: &str = "copilot-auto";

/// How a request's model was chosen, for its request row: Copilot Auto, a Smart Auto tier, or the client's own model.
fn routed_by_label(copilot_auto: bool, smart_tier: Option<SmartAutoTier>) -> String {
    match (copilot_auto, smart_tier) {
        (true, _) => ROUTED_BY_COPILOT_AUTO.to_owned(),
        (false, Some(tier)) => format!("smart-auto:{}", tier.as_str()),
        (false, None) => ROUTED_BY_PINNED.to_owned(),
    }
}

/// What a requested model routes as: a `hub/*` selector resolved to a concrete model, or any
/// other model with its fallback chain unchanged.
enum HubResolution {
    Concrete {
        primary: ModelId,
        fallbacks: Vec<String>,
        plan: Box<SmartAutoPlan>,
    },
    Resolved {
        primary: ModelId,
        fallbacks: Vec<String>,
    },
    NotHub(Vec<String>),
}

/// The Smart Auto route of one request, kept until its response is sent.
struct SmartAutoPlan {
    /// The conversation's affinity key, `None` when the request names no anchor.
    key: Option<AffinityKey>,
    tier: SmartAutoTier,
    role: WorkRole,
    plan_backed: bool,
    /// The user turn that the soft-switch budget counts.
    turn: usize,
    /// The effort the caller sent, which every model keeps when it supports it.
    requested: Option<EffortLevel>,
    /// The routed model, as a qualified id.
    model: String,
    /// The effort sent to the routed model.
    effort: Option<EffortLevel>,
    reason: RouteReason,
    /// A user directive chose the model, so its successful answer keeps the pin as the user's.
    user_pin: bool,
    /// The selection event each dispatch of this route starts from.
    template: SelectionEvent,
    /// The review of this route's answers; `None` serves a single stream.
    review: Option<ReviewGraph>,
    /// The latest user text, which reviewers read as the task.
    task: Option<String>,
    /// The pool ignored the profile filters, so its fallbacks skip them too.
    admits_filtered: bool,
}

/// What a successful routed answer commits to affinity.
#[derive(Clone)]
struct SmartAutoCommit {
    key: AffinityKey,
    model: String,
    role: WorkRole,
    plan_backed: bool,
    turn: usize,
    /// The pin is a user directive's, which role changes do not move.
    user_pin: bool,
    /// Cached prompt tokens (read plus write) of the answer, set once its usage is known.
    prefix_tokens: u64,
}

impl SmartAutoCommit {
    /// Pins the committed model for its role and plan backing in the affinity table.
    fn apply(&self, state: &AppState) {
        state.smart_auto_affinity().commit(
            &self.key,
            &self.model,
            self.role,
            self.plan_backed,
            self.turn,
            Instant::now(),
        );
        state
            .smart_auto_affinity()
            .record_prefix(&self.key, self.prefix_tokens);
        if self.user_pin {
            state
                .smart_auto_affinity()
                .mark_user_pin(&self.key, &self.model);
        }
    }
}

impl SmartAutoPlan {
    /// The effort for `model_id`: the routed effort on the routed model, else the same objective
    /// snapped to that model's own published levels.
    fn effort_for(&self, state: &AppState, model_id: &ModelId) -> Option<EffortLevel> {
        if model_id.qualified() == self.model {
            return self.effort;
        }
        let snapshot = state.all_model_descriptors();
        let levels = snapshot
            .for_model(&model_id.profile, &model_id.model)?
            .effort_levels
            .as_slice();
        SmartAutoEffort::select(
            self.tier,
            self.role,
            self.plan_backed,
            self.requested,
            levels,
        )
    }

    /// The commit for an answer with `status` from `served`. Only a 2xx commits, and only once
    /// the body has completed.
    fn commit(&self, status: u16, served: &ModelId) -> Option<SmartAutoCommit> {
        let key = self.key?;
        if !SUCCESS_STATUS_RANGE.contains(&status) {
            return None;
        }
        let model = served.qualified();
        Some(SmartAutoCommit {
            key,
            user_pin: self.user_pin && model == self.model,
            model,
            role: self.role,
            plan_backed: self.plan_backed,
            turn: self.turn,
            prefix_tokens: 0,
        })
    }
}

/// Resolves a `hub/*` primary to the pick from the eligible pool, and keeps only pool fallbacks,
/// so deny wins on every attempt. In memory only; any other model costs one string compare.
#[allow(
    clippy::too_many_lines,
    reason = "The hub resolution walks each selector form in one place"
)]
fn resolve_hub(
    state: &AppState,
    config: &HubConfig,
    headers: &HeaderMap,
    bodies: &AttemptBodies<'_>,
    requested: &ModelId,
    fallbacks: Vec<String>,
) -> Result<HubResolution, AppError> {
    if requested.profile == "free" {
        return resolve_free_group(state, config, requested, fallbacks);
    }
    if requested.profile != HubSelector::NAMESPACE {
        return Ok(HubResolution::NotHub(fallbacks));
    }
    let Some(selector) = HubSelector::parse(&requested.qualified(), &config.smart_auto_presets)?
    else {
        return Ok(HubResolution::NotHub(fallbacks));
    };
    let caller = SmartAutoHeaders::from_headers(headers)?;
    let rules = state.smart_auto_rules().current();
    let endpoint = match bodies.route {
        RouteKind::OpenAi => bare_path(bodies.upstream_path),
        RouteKind::Anthropic => MESSAGES_ENDPOINT,
    };
    let (path, body) = bodies.auto_input();
    let signals = TurnSignals::from_body(
        path,
        body,
        bodies.original.len(),
        claude_code_session_id(headers),
    );
    let profiles = concrete_profile_filter(headers);
    let (policy, use_profile_filters) = rules.apply_role(
        caller.rules_mode.unwrap_or_default(),
        hub_policy(config, &rules, &selector, &caller),
        &signals,
    )?;
    // The free-agent selectors keep the filters: `MODELS` is what keeps paid models out of them.
    let use_profile_filters = use_profile_filters || selector.free_agent;
    let snapshot = state.smart_auto_descriptors(use_profile_filters);
    let mut pool = SmartAutoPool::eligible_for(
        &snapshot,
        &policy,
        endpoint,
        signals.estimated_prompt_tokens,
        signals.has_image,
    );
    pool.retain(|descriptor| {
        let Some((profile, _)) = descriptor.qualified_id.split_once('/') else {
            return false;
        };
        config
            .profile(profile)
            .is_none_or(|profile| profile.peer.as_ref().is_none_or(|peer| peer.smart_auto))
    });
    if let Some(profiles) = &profiles {
        pool.retain(|descriptor| profiles.allows(&descriptor.qualified_id));
    }
    pool.retain(|descriptor| free_agent_admits(config, &selector, descriptor));
    // Models that just failed, or whose quota is used up, sit out. When that would leave nothing,
    // the pool stays whole: a model that may fail beats a certain 400.
    let live = SmartAutoLive::collect(
        state,
        endpoint,
        &pool,
        signals.estimated_prompt_tokens,
        Instant::now(),
    );
    let sits_out = |descriptor: &&ModelDescriptor| {
        live.unavailable
            .contains(strip_window_suffix(&descriptor.qualified_id).0)
    };
    if pool.iter().any(|descriptor| !sits_out(descriptor)) {
        pool.retain(|descriptor| !sits_out(descriptor));
    }
    let affinity_key = AffinityKey::new(&signals, &caller, &policy, endpoint);
    let affinity_scope = AffinityKey::scope(&signals, &caller);
    let selector_name = requested.qualified();
    // Smart Auto ignores the effort the client sends: the hub picks it from the tier and role.
    let requested = None;
    let usage = state.model_usage();
    let anchor = affinity_key
        .as_ref()
        .map(|key| (state.smart_auto_affinity(), key));
    let decision = SmartAutoRouter::route(
        &pool,
        &policy,
        &signals,
        anchor,
        &usage,
        &live.signals,
        task_id(headers).as_deref(),
        &state.task_model_scores(),
        requested,
        Instant::now(),
    )
    .ok_or_else(|| {
        no_eligible_model(
            &selector,
            &policy,
            profiles.as_ref(),
            endpoint,
            signals.has_image,
        )
    })?;
    let primary = ModelId::parse(&decision.model.qualified_id).ok_or_else(|| {
        no_eligible_model(
            &selector,
            &policy,
            profiles.as_ref(),
            endpoint,
            signals.has_image,
        )
    })?;
    let tier = policy.tier.unwrap_or_default();
    state.smart_auto_decisions().record(SmartAutoDecision {
        ts_ms: now_ms(),
        session: signals.session_id.clone(),
        tier: tier.as_str(),
        role: decision.role,
        effort: decision.effort.map(EffortLevel::as_str),
        model: decision.model.qualified_id.clone(),
        reason: decision.reason.as_str(),
        why: decision.why.clone(),
    });
    let log = state.selection_log();
    let worker_raw = caller.worker.clone().or_else(|| signals.session_id.clone());
    let worker = worker_raw
        .as_deref()
        .map(|raw| log.scope_key(ScopeKind::Worker, raw));
    if signals.tool_continuation
        && let Some(worker_key) = &worker
        && let Some(attempt) = state.attempt_tracker().last_completed(worker_key)
        && let Some(text) = last_tool_result_text(body)
    {
        classify_outcome_later(state, attempt, worker_key.clone(), text);
    }
    let template = SelectionEvent {
        workflow: caller
            .parent
            .as_deref()
            .map(|raw| log.scope_key(ScopeKind::Workflow, raw)),
        turn: worker
            .as_ref()
            .map(|key| log.scope_key(ScopeKind::Turn, &format!("{key}:{}", signals.user_turns))),
        worker,
        selector: Some(selector_name),
        tier: Some(tier.as_str().to_owned()),
        role: Some(decision.role),
        plan_backed: Some(decision.plan_backed),
        affinity_scope,
        pin_miss: decision.pin_miss,
        reason: Some(decision.reason.as_str().to_owned()),
        why: Some(decision.why),
        requested_effort: requested,
        ..SelectionEvent::new(
            SelectionStage::Solver,
            SelectionState::Selected,
            decision.model.qualified_id.clone(),
        )
    };
    let review = ReviewGraph::plan(
        &ReviewRequest {
            tier,
            role: decision.role,
            plan_backed: decision.plan_backed,
            solver: &decision.model.qualified_id,
            policy: &policy,
            snapshot: snapshot.as_ref(),
            endpoint,
            evidence_tokens: signals.estimated_prompt_tokens,
            admits: &|id: &str| {
                profiles.as_ref().is_none_or(|filter| filter.allows(id))
                    && !live.unavailable.contains(strip_window_suffix(id).0)
                    && !live.signals.is_broken(id)
            },
        },
        &|profile: &str| {
            config
                .profile(profile)
                .is_some_and(|found| found.managed.is_some() || found.local.is_some())
        },
    );
    if review.is_none()
        && is_responses_endpoint(endpoint)
        && matches!(tier, SmartAutoTier::Balance | SmartAutoTier::Intelligence)
    {
        // A Responses caller is streamed unreviewed; history names the skip.
        state.selection_log().record(SelectionEvent {
            reason: Some("review_skipped: responses_route".to_owned()),
            ..template.in_state(SelectionState::Selected)
        });
    }
    let plan = SmartAutoPlan {
        key: affinity_key,
        tier,
        role: decision.role,
        plan_backed: decision.plan_backed,
        turn: signals.user_turns,
        requested,
        model: decision.model.qualified_id.clone(),
        effort: decision.effort,
        reason: decision.reason,
        user_pin: decision.user_pin,
        template,
        review,
        task: signals.last_user_text.clone(),
        admits_filtered: !use_profile_filters,
    };
    // The explicit chain first, then the next best models of the same pool: a pick that hangs
    // or fails is answered by another model inside this request, not by an error.
    let mut fallbacks = retain_eligible(fallbacks, Some(&pool));
    let mut taken = vec![decision.model.qualified_id.clone()];
    taken.extend(fallbacks.iter().cloned());
    fallbacks.extend(SmartAutoRouter::runners_up(
        &pool,
        tier,
        RoleDecision {
            role: decision.role,
            plan_backed: decision.plan_backed,
            reason: RoleReason::CallerHint,
        },
        &taken,
        &usage,
        &live.signals,
        task_id(headers).as_deref(),
        &state.task_model_scores(),
        IMPLICIT_FALLBACKS,
    ));
    Ok(HubResolution::Concrete {
        primary,
        fallbacks,
        plan: Box::new(plan),
    })
}

/// Lower sorts first: the Smart Auto quality table (0-100, mean of the role columns), best first.
fn quality_rank(id: &str) -> i64 {
    #[allow(clippy::cast_possible_truncation, reason = "a 0-100 score times 10")]
    let tenths = (SmartAutoSuitability::quality_pct(id, None) * 10.0).round() as i64;
    -tenths
}

/// Stripped ids of the models Smart Auto may pick under the active rules, on any client route.
fn free_group_eligible_ids(state: &AppState, config: &HubConfig) -> HashSet<String> {
    let Ok(Some(selector)) =
        HubSelector::parse("hub/smart-auto-balance", &std::collections::BTreeMap::new())
    else {
        return HashSet::new();
    };
    let policy = hub_policy(
        config,
        &state.smart_auto_rules().current(),
        &selector,
        &SmartAutoHeaders::default(),
    );
    let snapshot = state.model_descriptors();
    [CHAT_ENDPOINT, RESPONSES_ENDPOINT, MESSAGES_ENDPOINT]
        .into_iter()
        .flat_map(|endpoint| SmartAutoPool::eligible(&snapshot, &policy, endpoint, 0))
        .map(|descriptor| strip_window_suffix(&descriptor.qualified_id).0.to_owned())
        .collect()
}

#[allow(
    clippy::too_many_lines,
    reason = "The free group filters, ranks and applies quota in one place"
)]
fn resolve_free_group(
    state: &AppState,
    config: &HubConfig,
    requested: &ModelId,
    _fallbacks: Vec<String>,
) -> Result<HubResolution, AppError> {
    let private_only = match requested.model.as_str() {
        "auto" => false,
        "private" => true,
        _ => {
            return Err(AppError::BadRequest(format!(
                "unknown free model group: {}",
                requested.model
            )));
        }
    };
    let free_order = state.free_order().current();
    let probes = state.model_probes();
    let now = crate::services::store::now_ms();
    let mut candidates = config
        .profiles
        .iter()
        .filter(|profile| profile.enabled && profile.provider.is_some())
        .filter(|profile| !profile.keys().is_empty())
        .filter(|profile| {
            !private_only
                || profile.data_policy == crate::services::data_policy::DataPolicy::NoTrain
        })
        .flat_map(|profile| {
            state
                .model_descriptors()
                .iter()
                .filter(|descriptor| descriptor.profile == profile.name)
                .filter(|descriptor| {
                    descriptor
                        .qualified_id
                        .split_once('/')
                        .is_some_and(|(_, model)| profile.offers_free_group_model(model))
                })
                .filter(|descriptor| crate::services::free_eligibility::fits_worker(descriptor))
                .filter_map(|descriptor| {
                    let standing = probes.standing(&descriptor.qualified_id, now);
                    (standing != crate::services::model_probe::Standing::Unusable)
                        .then_some((descriptor, standing))
                })
                .map(|(descriptor, standing)| {
                    (
                        descriptor.qualified_id.clone(),
                        (
                            standing.rank(),
                            quality_rank(&descriptor.qualified_id),
                            crate::services::free_order::rank(
                                &free_order,
                                profile.provider.as_deref(),
                            ),
                            crate::services::free_eligibility::worker_rank(descriptor),
                            crate::services::free_eligibility::model_rank(&descriptor.qualified_id),
                        ),
                    )
                })
                .collect::<Vec<_>>()
        })
        .filter(|(id, _)| !config.excludes_qualified(id))
        .collect::<Vec<_>>();
    // The Smart Auto eligible pool (rules, deny lists, minima) filters the group too. An empty
    // result keeps the unfiltered order: a free model that may fail beats no model.
    let eligible = free_group_eligible_ids(state, config);
    let filtered = candidates
        .iter()
        .filter(|(id, _)| eligible.contains(strip_window_suffix(id).0))
        .cloned()
        .collect::<Vec<_>>();
    if filtered.is_empty() && !candidates.is_empty() {
        tracing::warn!(
            group = %requested.qualified(),
            "no free model passes the Smart Auto filters; using the unfiltered order"
        );
        candidates.sort_by_key(|(_, rank)| (rank.0, rank.2, rank.3, rank.4));
    } else {
        candidates = filtered;
        candidates.sort_by_key(|(_, rank)| *rank);
    }
    let mut candidates = candidates.into_iter().map(|(id, _)| id).collect::<Vec<_>>();
    let mut seen = HashSet::new();
    candidates.retain(|id| seen.insert(strip_window_suffix(id).0.to_owned()));
    let (kept, skipped) = state.quota().filter_chain(
        candidates.clone(),
        |profile| config.profile(profile).map_or(1, |p| p.keys().len().max(1)),
        1,
        crate::services::store::now_ms(),
    );
    for (id, until, reason) in &skipped {
        tracing::info!(model = %id, ?until, %reason, "free group skips a model without quota");
    }
    if kept.is_empty() && !skipped.is_empty() {
        let soonest = skipped.iter().filter_map(|(_, until, _)| *until).min();
        let wait = soonest.map_or(60, |when| {
            when.saturating_sub(crate::services::store::now_ms()) / 1000
        });
        return Err(AppError::Rejected(
            StatusCode::TOO_MANY_REQUESTS,
            format!(
                "every {} model is out of quota; the earliest resets in {wait} s",
                requested.qualified()
            ),
        ));
    }
    candidates = kept;
    let primary = candidates
        .first()
        .and_then(|id| ModelId::parse(id))
        .ok_or_else(|| {
            AppError::Rejected(
                StatusCode::SERVICE_UNAVAILABLE,
                format!(
                    "no eligible {} provider is available",
                    requested.qualified()
                ),
            )
        })?;
    Ok(HubResolution::Resolved {
        primary,
        fallbacks: candidates.into_iter().skip(1).collect(),
    })
}

/// The policy of a `hub/*` turn: rules, then the selector, then the caller's headers. A tier
/// header overrides the tier the selector names; every other header only tightens. The models
/// of a `KIND=local` profile stay out unless an allow glob names them, so a turn never starts one.
/// For `hub/free-agent` and `hub/free-agent-private`: a free provider's model that fits a coding
/// worker (tool calling not refused, 32k context, not on the deny list); private also needs a
/// no-train profile. Every other selector admits all.
pub(crate) fn free_agent_admits(
    config: &HubConfig,
    selector: &HubSelector,
    descriptor: &ModelDescriptor,
) -> bool {
    if !selector.free_agent {
        return true;
    }
    let Some((profile_name, model)) = descriptor.qualified_id.split_once('/') else {
        return false;
    };
    let Some(profile) = config.profile(profile_name) else {
        return false;
    };
    profile.enabled
        && profile.provider.is_some()
        && !profile.keys().is_empty()
        && (!selector.no_train
            || profile.data_policy == crate::services::data_policy::DataPolicy::NoTrain)
        && profile.offers_free_group_model(model)
        && crate::services::free_eligibility::fits_worker(descriptor)
}

pub(crate) fn hub_policy(
    config: &HubConfig,
    rules: &LoadedRules,
    selector: &HubSelector,
    caller: &SmartAutoHeaders,
) -> SmartAutoPolicy {
    let mut policy = rules.layer(
        caller.rules_mode.unwrap_or_default(),
        &selector.policy,
        &caller.policy,
    );
    if let Some(tier) = caller.policy.tier {
        policy.tier = Some(tier);
    }
    for profile in config.profiles.iter().filter(|p| p.local.is_some()) {
        policy
            .profile_exclude
            .entry(profile.name.clone())
            .or_default()
            .insert(EVERY_MODEL_GLOB.to_owned());
    }
    policy
}

/// The caller's `x-llm-hub-profiles` filter when it names a concrete profile. The `hub` name
/// only lists the virtual models, so a filter of `hub` alone leaves the pool unrestricted.
fn concrete_profile_filter(headers: &HeaderMap) -> Option<ProfileFilter> {
    concrete_profiles(ProfileFilter::from_request(None, headers))
}

/// `profiles` when it names a concrete profile, as `concrete_profile_filter` reads the header.
pub(crate) fn concrete_profiles(profiles: ProfileFilter) -> Option<ProfileFilter> {
    profiles
        .to_list()
        .split(',')
        .any(|name| !name.is_empty() && name != HubSelector::NAMESPACE)
        .then_some(profiles)
}

/// The 400 for a `hub/*` request that no model can serve, naming every active restriction.
fn no_eligible_model(
    selector: &HubSelector,
    policy: &SmartAutoPolicy,
    profiles: Option<&ProfileFilter>,
    endpoint: &str,
    has_image: bool,
) -> AppError {
    let tier = policy.tier.unwrap_or(selector.tier);
    let mut restrictions = vec![format!("tier {}", tier.as_str())];
    if let Some(profiles) = profiles {
        restrictions.push(format!("profiles {}", profiles.to_list().replace(',', "|")));
    }
    for allow_list in &policy.include {
        let globs: Vec<&str> = allow_list.iter().map(String::as_str).collect();
        restrictions.push(format!("include {}", globs.join("|")));
    }
    if !policy.exclude.is_empty() {
        let globs: Vec<&str> = policy.exclude.iter().map(String::as_str).collect();
        restrictions.push(format!("exclude {}", globs.join("|")));
    }
    for (name, minimum) in [
        ("min context", policy.min_context_tokens),
        ("min input", policy.min_input_tokens),
        ("min output", policy.min_output_tokens),
    ] {
        if let Some(minimum) = minimum {
            restrictions.push(format!("{name} {minimum} tokens"));
        }
    }
    if has_image {
        restrictions.push("image input".to_owned());
    }
    AppError::BadRequest(format!(
        "smart_auto_no_eligible_model: no model serves {namespace}/{name} on {endpoint} under: {}",
        restrictions.join(", "),
        namespace = HubSelector::NAMESPACE,
        name = selector.name,
    ))
}

/// What one request needs from the model that serves it, read once before the chain runs.
struct RequestNeeds<'a> {
    /// The client path, with any query string.
    path: &'a str,
    /// The upstream path and body. Scanned for images only when a model refuses them.
    input: (&'a str, &'a Value),
    /// Roughly one token per four request bytes.
    prompt_tokens: u64,
}

/// Why a model may not serve a request.
enum Refusal {
    /// The model cannot serve it: an image to a text-only model, or Copilot Auto off the chat path.
    Certain(String),
    /// The size estimate is over the model's known `limit` by more than the margin.
    Estimated { reason: String, limit: u64 },
    /// The profile's prefill guard expects the prompt to prefill slower than its budget.
    Guarded(String),
}

fn validate_peer_chain(
    config: &HubConfig,
    chain: &[ModelId],
    headers: &HeaderMap,
) -> Result<(), AppError> {
    let Some(peer) = chain
        .iter()
        .filter_map(|model| config.profile(&model.profile))
        .find(|profile| profile.peer.is_some())
    else {
        return Ok(());
    };
    let identity = peer
        .peer
        .as_ref()
        .map(|_| crate::configs::PeerConfig::identity_url(&peer.base_url))
        .unwrap_or_default();
    let via = headers
        .get(crate::services::peer::VIA_HEADER)
        .and_then(|value| value.to_str().ok())
        .unwrap_or_default();
    if via.split(',').any(|value| value.trim() == identity) {
        return Err(AppError::Rejected(
            StatusCode::LOOP_DETECTED,
            format!("peer loop detected for {}", peer.name),
        ));
    }
    let hops = headers
        .get(crate::services::peer::HOP_HEADER)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.parse::<usize>().ok())
        .unwrap_or(0);
    if hops >= crate::services::peer::MAX_HOPS {
        return Err(AppError::Rejected(
            StatusCode::LOOP_DETECTED,
            "peer hop limit exceeded (maximum 2)".to_string(),
        ));
    }
    Ok(())
}

fn filter_data_policy(
    state: &AppState,
    config: &HubConfig,
    chain: Vec<ModelId>,
    headers: &HeaderMap,
) -> Result<Vec<ModelId>, AppError> {
    if headers
        .get(crate::services::data_policy::DATA_POLICY_HEADER)
        .and_then(|value| value.to_str().ok())
        .is_none_or(|value| value.trim() != "no-train")
    {
        return Ok(chain);
    }
    let filtered = chain
        .into_iter()
        .filter(|model| {
            config.profile(&model.profile).is_some_and(|profile| {
                if profile.peer.is_some() {
                    state.peer_policy(&profile.name, &model.model) == Some(DataPolicy::NoTrain)
                } else {
                    profile.data_policy == DataPolicy::NoTrain
                }
            })
        })
        .collect::<Vec<_>>();
    if filtered.is_empty() {
        return Err(AppError::Rejected(
            StatusCode::SERVICE_UNAVAILABLE,
            "no no-train provider is available".to_owned(),
        ));
    }
    Ok(filtered)
}

/// The chain models that may serve the request, or the 400 naming every refusal. On a Responses
/// call, when only the size estimate refuses every model, the one with the largest known limit stays.
/// Elsewhere that 400 opens with Anthropic's "prompt is too long" wording.
fn servable_chain(
    state: &AppState,
    config: &HubConfig,
    chain: Vec<ModelId>,
    needs: &RequestNeeds<'_>,
) -> Result<Vec<ModelId>, AppError> {
    let mut servable = Vec::new();
    let mut refusals = Vec::new();
    let mut every_refusal_is_size = true;
    let mut roomiest: Option<(ModelId, u64, usize)> = None;
    // Only a guard skip ahead of the model that serves changes who serves, so only it notifies.
    let mut guarded = Vec::new();
    let mut first_servable = None;
    for (index, model) in chain.into_iter().enumerate() {
        match refusal(state, config, &model, needs) {
            None => {
                first_servable.get_or_insert(index);
                servable.push(model);
            }
            Some(Refusal::Certain(reason)) => {
                every_refusal_is_size = false;
                refusals.push(reason);
            }
            Some(Refusal::Guarded(reason)) => {
                every_refusal_is_size = false;
                guarded.push((index, prefill_guard_notification(&model, &reason)));
                refusals.push(reason);
            }
            Some(Refusal::Estimated { reason, limit }) => {
                refusals.push(reason);
                if roomiest.as_ref().is_none_or(|(_, best, _)| limit > *best) {
                    roomiest = Some((model, limit, index));
                }
            }
        }
    }
    let largest_limit = roomiest.as_ref().map(|(_, limit, _)| *limit);
    if servable.is_empty()
        && is_responses_endpoint(bare_path(needs.path))
        && let Some((model, _, index)) = roomiest
    {
        first_servable = Some(index);
        servable.push(model);
    }
    for notification in skipped_ahead(guarded, first_servable) {
        state.notifier().notify_guard(notification);
    }
    if servable.is_empty() {
        let reasons = refusals.join("; ");
        // Claude Code and opencode compact the conversation and retry only on Anthropic's wording.
        if every_refusal_is_size && let Some(limit) = largest_limit {
            return Err(AppError::BadRequest(format!(
                "prompt is too long: {} tokens > {limit} maximum. {reasons}",
                needs.prompt_tokens
            )));
        }
        return Err(AppError::BadRequest(reasons));
    }
    Ok(servable)
}

/// The guard events of chain positions before `serving`, or all of them when nothing serves.
fn skipped_ahead<T>(guarded: Vec<(usize, T)>, serving: Option<usize>) -> Vec<T> {
    guarded
        .into_iter()
        .filter(|(index, _)| serving.is_none_or(|serving| *index < serving))
        .map(|(_, event)| event)
        .collect()
}

/// Why `model_id` cannot serve the request, or `None` when it may be tried. Reads memory only.
/// A prompt within `PROMPT_REFUSAL_MARGIN_PERCENT` of the limit is tried, because the estimate overstates.
fn refusal(
    state: &AppState,
    config: &HubConfig,
    model_id: &ModelId,
    needs: &RequestNeeds<'_>,
) -> Option<Refusal> {
    let qualified = model_id.qualified();
    let is_copilot = config
        .profile(&model_id.profile)
        .is_some_and(|found| found.copilot.is_some());
    if is_copilot && AutoTier::from_model(&model_id.model).is_some() {
        // Copilot Auto checks the image and the prompt size of the model it picks.
        return (!serves_chat_path(needs.path)).then(|| {
            Refusal::Certain(format!(
                "{qualified} routes chat requests only; pick a model for {}",
                bare_path(needs.path)
            ))
        });
    }
    let snapshot = state.all_model_descriptors();
    let descriptor = snapshot.for_model(&model_id.profile, &model_id.model);
    let upstream = upstream_key(state, model_id);
    // With media fallback on, the attempt turns images into text, so the model may still serve.
    if !config.media_fallback.active()
        && refuses_images(state, model_id)
        && request_has_image(needs.input.0, needs.input.1)
    {
        return Some(Refusal::Certain(format!(
            "{qualified}: image input is not supported"
        )));
    }
    if let Some(reason) = prefill_guard_refusal(state, config, model_id, &qualified, needs) {
        return Some(Refusal::Guarded(reason));
    }
    // The declared window caps the known limit: `[200k]` gates a 1M model at 200k.
    let known = known_prompt_limit(state, model_id, is_copilot, &upstream, descriptor);
    let limit = [model_id.window, known].into_iter().flatten().min()?;
    // A limit that only Copilot's listing states understates real limits: let one request
    // through so the reply teaches the real one (see `observe_accepted_prompt`).
    if is_copilot && known == Some(limit) && listing_only_limit(state, model_id, &upstream) {
        return None;
    }
    let over_limit = needs.prompt_tokens.saturating_mul(100)
        > limit.saturating_mul(PROMPT_REFUSAL_MARGIN_PERCENT);
    over_limit.then(|| Refusal::Estimated {
        reason: format!(
            "{qualified}: a prompt of about {} tokens is over the known limit of {limit} tokens",
            needs.prompt_tokens
        ),
        limit,
    })
}

/// Why the profile's prefill guard skips `model_id`: its measured prefill time for the prompt is
/// over the guard budget. Reads memory only. A `count_tokens` call never prefills, so it passes.
fn prefill_guard_refusal(
    state: &AppState,
    config: &HubConfig,
    model_id: &ModelId,
    qualified: &str,
    needs: &RequestNeeds<'_>,
) -> Option<String> {
    let budget = guard_budget(config, model_id, needs)?;
    state
        .local_tuner()
        .prefill_refusal(qualified, needs.prompt_tokens, budget)
}

/// The prefill guard budget of `model_id`'s profile, when the guard is on and the request generates.
fn guard_budget(config: &HubConfig, model_id: &ModelId, needs: &RequestNeeds<'_>) -> Option<u64> {
    if bare_path(needs.path) == NATIVE_COUNT_TOKENS_PATH {
        return None;
    }
    config.profile(&model_id.profile)?.tuner.prefill_guard
}

/// Tells the tuner that a guarded `model_id` served the prompt, so the guard counts only the next
/// turn's new tokens. Both sides use the hub's byte estimate, never the upstream's count.
fn observe_warm_prefix(
    state: &AppState,
    config: &HubConfig,
    model_id: &ModelId,
    needs: &RequestNeeds<'_>,
) {
    if guard_budget(config, model_id, needs).is_some() {
        state
            .local_tuner()
            .observe(&model_id.qualified(), needs.prompt_tokens, now_ms());
    }
}

/// The guard event for a request the prefill guard kept from `model_id`.
fn prefill_guard_notification(model_id: &ModelId, reason: &str) -> Notification {
    let qualified = model_id.qualified();
    let now = now_ms();
    Notification {
        id: format!("tuner:{PREFILL_GUARD_RULE}:{qualified}:{now}"),
        kind: NotificationKind::Guard,
        source: crate::services::local_tuner::rules::SOURCE.to_owned(),
        severity: NotificationSeverity::Warning,
        title: format!("Prefill guard skipped {qualified}"),
        body: reason.to_owned(),
        profile: Some(model_id.profile.clone()),
        model: Some(model_id.model.clone()),
        rule: Some(PREFILL_GUARD_RULE.to_owned()),
        diff: None,
        actions: Notification::default_actions(NotificationKind::Guard),
        status: NotificationStatus::Pending,
        created_ms: now,
        updated_ms: now,
        result: None,
        muted: false,
    }
}

/// The smallest prompt size `model_id` is known to accept: a Copilot model's seeded or learned limit,
/// else the ceiling its descriptor reports, and any limit an upstream rejection named. `None` when none is known.
/// A bare id of a model whose known window is 1M+ lists 200k, so the hub holds it to 200k. An id
/// that carries its own window keeps it, and a bare id sent with the `context-1m` beta gets 1M.
fn declared_window(
    state: &AppState,
    config: &HubConfig,
    headers: &HeaderMap,
    mut id: ModelId,
) -> ModelId {
    if id.window.is_some() {
        return id;
    }
    // Claude Code strips the `[1m]` suffix from the model and sends the `context-1m` beta instead.
    let mut betas = headers
        .get_all(HEADER_ANTHROPIC_BETA)
        .iter()
        .filter_map(|value| value.to_str().ok())
        .flat_map(|value| value.split(','));
    if betas.any(|beta| beta.trim().starts_with(CONTEXT_1M_BETA_PREFIX)) {
        id.window = Some(CONTEXT_TOKENS_1M);
        return id;
    }
    let is_copilot = config
        .profile(&id.profile)
        .is_some_and(|found| found.copilot.is_some());
    let snapshot = state.all_model_descriptors();
    let descriptor = snapshot.for_model(&id.profile, &id.model);
    let upstream = upstream_key(state, &id);
    let known = known_prompt_limit(state, &id, is_copilot, &upstream, descriptor);
    if known.is_some_and(|limit| limit >= CONTEXT_TOKENS_1M) {
        id.window = Some(CONTEXT_TOKENS_200K);
    }
    id
}

/// True when no seeded, learned or observed limit and no upstream rejection exists for the model.
fn listing_only_limit(state: &AppState, model_id: &ModelId, upstream: &str) -> bool {
    !state
        .model_limits()
        .for_profile(&model_id.profile)
        .contains_key(upstream)
        && state
            .rejected_prompt_limit(&model_id.profile, upstream)
            .is_none()
}

/// Records the prompt size of a successful Copilot reply as a lower bound of the model's limit.
fn observe_accepted_prompt(
    state: &AppState,
    model_id: &ModelId,
    status: u16,
    path: &str,
    usage: &ScrapedUsage,
) {
    if status >= ERROR_STATUS_MIN || !is_copilot_profile(state, model_id) {
        return;
    }
    let prompt = if path.ends_with(MESSAGES_ENDPOINT) {
        usage.tokens_in + usage.cache_read_tokens + usage.cache_write_tokens
    } else {
        usage.tokens_in
    };
    if prompt == 0 {
        return;
    }
    let upstream = upstream_key(state, model_id);
    let snapshot = state.all_model_descriptors();
    let floor = snapshot
        .for_model(&model_id.profile, &model_id.model)
        .and_then(descriptor_ceiling);
    state.observe_prompt_tokens(&model_id.profile, &upstream, prompt, floor);
}

/// The known prompt limit of `model_id`, when one is known.
fn known_prompt_limit(
    state: &AppState,
    model_id: &ModelId,
    is_copilot: bool,
    upstream: &str,
    descriptor: Option<&ModelDescriptor>,
) -> Option<u64> {
    let configured = if is_copilot
        && let Some(entry) = state
            .model_limits()
            .for_profile(&model_id.profile)
            .get(upstream)
    {
        Some(entry.limit)
    } else {
        descriptor.and_then(descriptor_ceiling)
    };
    let rejected = state.rejected_prompt_limit(&model_id.profile, upstream);
    [configured, rejected].into_iter().flatten().min()
}

/// The smallest prompt or runtime capacity a descriptor reports. Conflicting and lower-bound
/// values are not ceilings.
fn descriptor_ceiling(descriptor: &ModelDescriptor) -> Option<u64> {
    [
        descriptor.input.as_ref().or(descriptor.context.as_ref()),
        descriptor.runtime_context.as_ref(),
    ]
    .into_iter()
    .flatten()
    .filter(|evidence| !evidence.conflict && !evidence.source.is_lower_bound())
    .map(|evidence| evidence.value)
    .min()
}

/// True for the routes Copilot Auto routes: chat completions, Responses and Anthropic messages.
fn serves_chat_path(path: &str) -> bool {
    let bare = bare_path(path);
    [CHAT_ENDPOINT, RESPONSES_ENDPOINT, MESSAGES_ENDPOINT]
        .into_iter()
        .any(|endpoint| bare.ends_with(endpoint))
}

/// The model id `model_id` is sent as: the catalog's upstream id, else the id the client wrote.
pub(crate) fn upstream_key(state: &AppState, model_id: &ModelId) -> String {
    state
        .upstream_model(&model_id.profile, &model_id.model)
        .map_or_else(|| model_id.model.clone(), |entry| entry.upstream_id)
}

/// True when `model_id`, after an endpoint refusal, now routes to another endpoint than `sent`.
fn routes_elsewhere(
    bodies: &AttemptBodies<'_>,
    state: &AppState,
    model_id: &ModelId,
    sent: &Attempt<'_>,
) -> bool {
    bodies
        .for_model(state, model_id)
        .is_ok_and(|next| next.path.as_str() != sent.path.as_str())
}

/// When `sent` is a Copilot 400 that refuses the chat-completions or messages endpoint, learns the
/// refusal and reports it as new (`true`). The reply always comes back, rebuilt when it was read.
async fn learn_refused_endpoint(
    state: &AppState,
    model_id: &ModelId,
    sent: Result<reqwest::Response, String>,
    path: &str,
) -> (Result<reqwest::Response, String>, bool) {
    let endpoint = [CHAT_ENDPOINT, MESSAGES_ENDPOINT]
        .into_iter()
        .find(|known| path.ends_with(known));
    let response = match (sent, endpoint) {
        (Ok(response), Some(_))
            if response.status() == StatusCode::BAD_REQUEST
                && is_copilot_profile(state, model_id) =>
        {
            response
        }
        (other, _) => return (other, false),
    };
    let endpoint = endpoint.unwrap_or_default();
    let (status, version, headers) = (
        response.status(),
        response.version(),
        response.headers().clone(),
    );
    let (raw, _) = read_upstream_capped(
        response,
        usize::try_from(MAX_REJECTION_BYTES).unwrap_or(usize::MAX),
    )
    .await;
    let refused = String::from_utf8_lossy(&raw).contains(NO_ENDPOINT_REFUSAL)
        && state.learn_endpoint_refused(&model_id.profile, &model_id.model, endpoint);
    let body = reqwest::Body::from(raw);
    (
        Ok(rebuilt_response(status, version, headers, body)),
        refused,
    )
}

/// The output cap `model_id` is known to accept: what a 400 taught, or the smaller of the output
/// and context sizes its provider lists.
fn known_output_cap(state: &AppState, model_id: &ModelId) -> Option<u64> {
    let upstream = upstream_key(state, model_id);
    let listed = state
        .all_model_descriptors()
        .for_model(&model_id.profile, &model_id.model)
        .and_then(|found| {
            [&found.output, &found.context]
                .into_iter()
                .flatten()
                .map(|evidence| evidence.value)
                .min()
        });
    [
        state.output_caps().learned(&model_id.profile, &upstream),
        listed,
    ]
    .into_iter()
    .flatten()
    .min()
}

/// Lowers the output cap of the attempt to what the model accepts, before anything is sent.
fn clamp_known_output_cap(state: &AppState, model_id: &ModelId, attempt: &mut Attempt<'_>) {
    let Some(limit) = known_output_cap(state, model_id) else {
        return;
    };
    let Ok(mut body) = serde_json::from_slice::<Value>(&attempt.body) else {
        return;
    };
    if !OutputCaps::clamp(&mut body, limit) {
        return;
    }
    let Ok(clamped) = serde_json::to_vec(&body) else {
        return;
    };
    attempt.body = Bytes::from(clamped);
    state.output_caps().count_clamped();
}

/// Drops the message fields `model_id` refused before, so the request is not rejected again.
fn strip_refused_fields(state: &AppState, model_id: &ModelId, attempt: &mut Attempt<'_>) {
    let fields = state
        .message_fields()
        .learned(&model_id.profile, &upstream_key(state, model_id));
    if fields.is_empty() {
        return;
    }
    let Ok(mut body) = serde_json::from_slice::<Value>(&attempt.body) else {
        return;
    };
    let mut changed = false;
    for field in &fields {
        changed |= MessageFields::strip(&mut body, field);
    }
    if let (true, Ok(stripped)) = (changed, serde_json::to_vec(&body)) {
        attempt.body = Bytes::from(stripped);
    }
}

/// When `sent` is a 400 that calls one message property unsupported, learns it and sends the
/// attempt once more without it. Any other reply comes back unchanged.
async fn retry_without_refused_field(
    state: &AppState,
    model_id: &ModelId,
    sender: &AttemptSender<'_>,
    attempt: &mut Attempt<'_>,
    sent: Result<reqwest::Response, String>,
) -> Result<reqwest::Response, String> {
    let response = match sent {
        Ok(response) if response.status() == StatusCode::BAD_REQUEST => response,
        other => return other,
    };
    let (status, version, headers) = (
        response.status(),
        response.version(),
        response.headers().clone(),
    );
    let (raw, _) = read_upstream_capped(
        response,
        usize::try_from(MAX_REJECTION_BYTES).unwrap_or(usize::MAX),
    )
    .await;
    if MessageFields::needs_thought_signature(&String::from_utf8_lossy(&raw)) {
        let mut body = serde_json::from_slice::<Value>(&attempt.body).ok();
        let signed = body
            .as_mut()
            .is_some_and(MessageFields::add_thought_signature);
        if let (true, Some(Ok(bytes))) = (signed, body.map(|value| serde_json::to_vec(&value))) {
            attempt.body = Bytes::from(bytes);
            return sender.send(attempt.body.clone()).await;
        }
    }
    // A thinking block bound to another conversation cannot be fixed: the history loses its
    // reasoning fields and goes out once more.
    if !attempt.native_messages
        && attempt.path.as_str() == UPSTREAM_CHAT_COMPLETIONS
        && anthropic::request::is_invalid_thinking_signature(&raw)
    {
        let mut body = serde_json::from_slice::<Value>(&attempt.body).ok();
        let stripped = body.as_mut().is_some_and(MessageFields::strip_reasoning);
        if let (true, Some(Ok(bytes))) = (stripped, body.map(|value| serde_json::to_vec(&value))) {
            attempt.body = Bytes::from(bytes);
            return sender.send(attempt.body.clone()).await;
        }
    }
    let stripped =
        MessageFields::refused_property(&String::from_utf8_lossy(&raw)).and_then(|field| {
            let mut body = serde_json::from_slice::<Value>(&attempt.body).ok()?;
            MessageFields::strip(&mut body, &field).then(|| (field, serde_json::to_vec(&body).ok()))
        });
    let Some((field, Some(body))) = stripped else {
        return Ok(rebuilt_response(
            status,
            version,
            headers,
            reqwest::Body::from(raw),
        ));
    };
    state
        .message_fields()
        .learn(&model_id.profile, &upstream_key(state, model_id), &field);
    attempt.body = Bytes::from(body);
    sender.send(attempt.body.clone()).await
}

/// When `sent` is a 400 that names a token limit below the cap the attempt asked for, learns the
/// limit and sends the attempt once more under it. Any other reply comes back unchanged.
async fn retry_with_output_cap(
    state: &AppState,
    model_id: &ModelId,
    sender: &AttemptSender<'_>,
    attempt: &mut Attempt<'_>,
    sent: Result<reqwest::Response, String>,
) -> Result<reqwest::Response, String> {
    let response = match sent {
        Ok(response) if response.status() == StatusCode::BAD_REQUEST => response,
        other => return other,
    };
    let (status, version, headers) = (
        response.status(),
        response.version(),
        response.headers().clone(),
    );
    let (raw, _) = read_upstream_capped(
        response,
        usize::try_from(MAX_REJECTION_BYTES).unwrap_or(usize::MAX),
    )
    .await;
    let limit = OutputCaps::limit_from_message(&String::from_utf8_lossy(&raw));
    let clamped = limit.and_then(|limit| {
        let mut body = serde_json::from_slice::<Value>(&attempt.body).ok()?;
        OutputCaps::clamp(&mut body, limit).then(|| (limit, serde_json::to_vec(&body).ok()))
    });
    let Some((limit, Some(body))) = clamped else {
        return Ok(rebuilt_response(
            status,
            version,
            headers,
            reqwest::Body::from(raw),
        ));
    };
    state
        .output_caps()
        .learn(&model_id.profile, &upstream_key(state, model_id), limit);
    state.output_caps().count_retried();
    attempt.body = Bytes::from(body);
    sender.send(attempt.body.clone()).await
}

/// When `sent` is a 500 that refuses image input, learns the refusal and sends the attempt once
/// more with its media as text. Any other reply comes back unchanged.
async fn resend_as_text(
    state: &AppState,
    model_id: &ModelId,
    sender: &AttemptSender<'_>,
    attempt: &mut Attempt<'_>,
    sent: Result<reqwest::Response, String>,
) -> Result<reqwest::Response, String> {
    let response = match sent {
        Ok(response) if response.status() == StatusCode::INTERNAL_SERVER_ERROR => response,
        other => return other,
    };
    let (status, version, headers) = (
        response.status(),
        response.version(),
        response.headers().clone(),
    );
    let (raw, _) = read_upstream_capped(response, MAX_TRANSFORM_BUFFER_BYTES).await;
    if !String::from_utf8_lossy(&raw).contains(IMAGE_INPUT_REJECTION) {
        return Ok(rebuilt_response(
            status,
            version,
            headers,
            reqwest::Body::from(raw),
        ));
    }
    learn_image_refusal(state, model_id, status.as_u16(), &raw);
    tracing::info!(
        model = %model_id.qualified(),
        "the model refused an image; media fallback sends the attempt again as text"
    );
    let body = std::mem::take(&mut attempt.body);
    attempt.body = media_fallback::convert(state, attempt.path.as_str(), body).await;
    sender.send(attempt.body.clone()).await
}

/// Whether `model_id` cannot read images: its descriptor reports no vision, or it refused one before.
pub(crate) fn refuses_images(state: &AppState, model_id: &ModelId) -> bool {
    let snapshot = state.all_model_descriptors();
    snapshot
        .for_model(&model_id.profile, &model_id.model)
        .and_then(|found| found.vision)
        == Some(false)
        || state.vision_unsupported(&model_id.profile, &upstream_key(state, model_id))
}

/// Learns that `model_id` refuses image input when an upstream 500 body says so.
fn learn_image_refusal(state: &AppState, model_id: &ModelId, status: u16, body: &[u8]) {
    if status != StatusCode::INTERNAL_SERVER_ERROR.as_u16() {
        return;
    }
    if !String::from_utf8_lossy(body).contains(IMAGE_INPUT_REJECTION) {
        return;
    }
    state.learn_vision_unsupported(&model_id.profile, &upstream_key(state, model_id));
}

/// Learns that a caption model refuses images: a 500 that says so, or a 400 that finds no
/// endpoint for the image request while the model still serves chat-completions.
/// Media fallback then skips the model without a call.
fn learn_caption_refusal(state: &AppState, model_id: &ModelId, status: u16, body: &[u8]) {
    let text = String::from_utf8_lossy(body);
    let no_image_endpoint = status == StatusCode::BAD_REQUEST.as_u16()
        && text.contains(NO_ENDPOINT_REFUSAL)
        && !state.endpoint_refused(&model_id.profile, &model_id.model, CHAT_ENDPOINT);
    let refused = (status == StatusCode::INTERNAL_SERVER_ERROR.as_u16()
        && text.contains(IMAGE_INPUT_REJECTION))
        || no_image_endpoint;
    if refused {
        state.learn_vision_unsupported(&model_id.profile, &upstream_key(state, model_id));
    }
}

/// The request in each form an attempt can send: translated for a chat-completions
/// upstream, or the caller's own Anthropic body for a native `/v1/messages` model.
struct AttemptBodies<'a> {
    original: &'a Bytes,
    json_body: Option<Value>,
    boundary: Option<String>,
    /// The caller's headers, without `anthropic-beta` on the Anthropic route.
    headers: Cow<'a, HeaderMap>,
    upstream_path: &'a str,
    force_identity_encoding: bool,
    route: RouteKind,
    plan: TransformPlan,
    /// The untranslated Anthropic body and its headers; `None` off the
    /// Anthropic route.
    native: Option<(Value, HeaderMap)>,
    /// A native response is already in the client's shape.
    passthrough_plan: TransformPlan,
}

/// What one attempt sends, and how its response is delivered.
struct Attempt<'a> {
    path: UpstreamPath<'a>,
    headers: &'a HeaderMap,
    body: Bytes,
    force_identity_encoding: bool,
    route: RouteKind,
    plan: &'a TransformPlan,
    /// A native Copilot `/v1/messages` attempt.
    native_messages: bool,
    reply_rewrite: ReplyRewrite,
}

/// The rewrite an attempt's raw upstream reply goes through before `deliver`.
enum ReplyRewrite {
    None,
    /// A Copilot Claude model on `/chat/completions`, which may answer in
    /// Anthropic shape; see [`repair_native_reply`].
    NativeReply,
    /// A streaming Copilot `/responses` attempt; see [`stabilize_item_ids`].
    StableItemIds,
    /// An Anthropic request bridged to a Responses-only Copilot model; see
    /// [`anthropic_from_responses`].
    AnthropicFromResponses {
        served_model: String,
        names: NameMap,
    },
    /// A chat-completions request bridged to a Responses-only Copilot model; see
    /// [`chat_from_responses`].
    ChatFromResponses {
        served_model: String,
        names: NameMap,
        include_usage: bool,
    },
}

impl ReplyRewrite {
    async fn apply(&self, response: reqwest::Response) -> reqwest::Response {
        match self {
            ReplyRewrite::None => response,
            ReplyRewrite::NativeReply => repair_native_reply(response),
            ReplyRewrite::StableItemIds => stabilize_item_ids(response),
            ReplyRewrite::AnthropicFromResponses {
                served_model,
                names,
            } => anthropic_from_responses(response, served_model, names).await,
            ReplyRewrite::ChatFromResponses {
                served_model,
                names,
                include_usage,
            } => chat_from_responses(response, served_model, names, *include_usage).await,
        }
    }
}

impl<'a> AttemptBodies<'a> {
    /// The client's own body: the untranslated Anthropic body on that route, else the JSON body.
    fn client_body(&self) -> Option<&Value> {
        self.native
            .as_ref()
            .map(|(body, _)| body)
            .or(self.json_body.as_ref())
    }

    /// Copies the hub session header of `headers` into the attempt headers.
    fn set_session_header(&mut self, headers: &HeaderMap) {
        let Some(session) = headers.get(crate::consts::HEADER_SESSION_ID) else {
            return;
        };
        self.headers
            .to_mut()
            .insert(crate::consts::HEADER_SESSION_ID, session.clone());
        if let Some((_, native_headers)) = &mut self.native {
            native_headers.insert(crate::consts::HEADER_SESSION_ID, session.clone());
        }
    }

    /// Parses, translates and transforms the request once, before the chain
    /// runs, and returns it with the primary model.
    fn prepare(
        state: &AppState,
        path_and_query: &'a str,
        headers: &'a HeaderMap,
        body: &'a Bytes,
        route: RouteKind,
    ) -> Result<(AttemptBodies<'a>, ModelId), AppError> {
        let config = state.config();
        let mut json_body: Option<Value> = if body.is_empty() {
            None
        } else {
            serde_json::from_slice(body).ok()
        };

        // A native `/v1/messages` attempt sends the client's own Anthropic body,
        // so keep it before translation replaces it.
        // Server tools are dropped here: Copilot's native endpoint rejects them with a 400.
        // Enabled thinking becomes adaptive: Copilot's native endpoint rejects it on Haiku 5.5.
        // Placeholder-signed thinking is dropped: Copilot rejects it as an invalid signature.
        // Text and content documents become text blocks: Copilot accepts only base64 and url.
        let native = json_body
            .clone()
            .filter(|_| route == RouteKind::Anthropic)
            .map(|mut anthropic_body| {
                anthropic::request::drop_server_tools(&mut anthropic_body);
                anthropic::request::adaptive_thinking(&mut anthropic_body);
                anthropic::request::drop_placeholder_thinking(&mut anthropic_body);
                anthropic::request::inline_text_documents(&mut anthropic_body);
                (anthropic_body, with_anthropic_version(headers))
            });

        // Translate first so everything downstream sees exactly one body shape.
        if route == RouteKind::Anthropic {
            json_body = Some(anthropic::request::to_openai(json_body.as_ref())?);
        }

        let boundary = multipart_boundary(headers);
        let primary = requested_model(json_body.as_ref(), body, boundary.as_deref());

        let Some(primary) = primary else {
            // No model in the body (e.g. GET without body): need a profile from the path? Reject clearly.
            return Err(AppError::BadRequest(
                "request body must contain a \"model\" field shaped <profile>/<model>".to_string(),
            ));
        };

        let primary_id = parse_model_or_alias(state, &primary)?;
        inject_stream_usage(&mut json_body);

        // The single request-side transform seam. It runs once, before the chain is
        // built, so every attempt sends byte-identical bytes.
        let plan = transforms::apply_request(
            &mut json_body,
            headers,
            config.stream_role_inject,
            config.copilot_models(),
        );
        // Whenever the hub reads the response body itself it must be handed
        // uncompressed bytes; passthrough requests keep the caller's header.
        let force_identity_encoding =
            route == RouteKind::Anthropic || plan.wants_response_transform();

        // The Anthropic route always targets the upstream's chat-completions
        // endpoint, whatever the client-facing path was.
        let upstream_path = match route {
            RouteKind::OpenAi => path_and_query,
            RouteKind::Anthropic => ANTHROPIC_UPSTREAM_PATH,
        };

        let headers = if route == RouteKind::Anthropic {
            let mut translated = headers.clone();
            translated.remove(HEADER_ANTHROPIC_BETA);
            Cow::Owned(translated)
        } else {
            Cow::Borrowed(headers)
        };
        let bodies = AttemptBodies {
            original: body,
            json_body,
            boundary,
            headers,
            upstream_path,
            force_identity_encoding,
            route,
            plan,
            native,
            passthrough_plan: TransformPlan::default(),
        };
        Ok((bodies, primary_id))
    }

    /// Errors only for a chat-completions request a Responses-only model cannot carry.
    fn for_model(&self, state: &AppState, model_id: &ModelId) -> Result<Attempt<'_>, String> {
        let catalog = state.upstream_model(&model_id.profile, &model_id.model);
        // Copilot lists Claude ids dotted, the hub advertises them dashed; an
        // id missing from the catalog is sent as the client wrote it.
        let sent_id = ModelId {
            profile: model_id.profile.clone(),
            model: catalog
                .as_ref()
                .map_or_else(|| model_id.model.clone(), |m| m.upstream_id.clone()),
            window: None,
        };
        let native = self.native.as_ref().filter(|_| {
            catalog.as_ref().is_some_and(|m| m.native_messages)
                && !state.endpoint_refused(&sent_id.profile, &sent_id.model, MESSAGES_ENDPOINT)
        });
        let bridged = self
            .native
            .as_ref()
            .filter(|_| native.is_none() && serves_only_responses(state, &sent_id));
        if let Some((anthropic_body, _)) = bridged {
            return Ok(self.responses_attempt(anthropic_body, state, &sent_id, model_id));
        }
        if let Some(chat) = self
            .json_body
            .as_ref()
            .filter(|chat| self.bridges_chat_completions(state, &sent_id, chat))
        {
            return self.chat_responses_attempt(chat, state, &sent_id, model_id);
        }
        let path = native_count_tokens_path(self.upstream_path, catalog.as_ref())
            .unwrap_or(UpstreamPath::Strip(self.upstream_path));
        let reply_rewrite = if may_reply_natively(state, self.upstream_path, &sent_id) {
            ReplyRewrite::NativeReply
        } else if streams_copilot_responses(state, path, self.json_body.as_ref(), &sent_id) {
            ReplyRewrite::StableItemIds
        } else {
            ReplyRewrite::None
        };
        let attempt = match native {
            // The request transforms only ever touched the translated body,
            // and the response, error bodies included, goes back untouched.
            Some((anthropic_body, native_headers)) => Attempt {
                path: UpstreamPath::Verbatim(MESSAGES_ENDPOINT),
                headers: native_headers,
                body: json_for_attempt(
                    anthropic_body,
                    self.original,
                    &sent_id,
                    &state.unsupported_body_fields(&model_id.profile),
                    Some(&CacheHint::Anthropic),
                ),
                // An "Extra inputs" 400 is read to learn the rejected field.
                force_identity_encoding: true,
                route: RouteKind::OpenAi,
                plan: &self.passthrough_plan,
                native_messages: true,
                reply_rewrite: ReplyRewrite::None,
            },
            None => Attempt {
                path,
                headers: &self.headers,
                body: body_for_attempt(
                    self.json_body.as_ref(),
                    self.original,
                    self.boundary.as_deref(),
                    &sent_id,
                    self.cache_hint(state, &sent_id).as_ref(),
                    self.drops_prompt_cache_key(state, &sent_id),
                ),
                // A rewrite reads the body, so it must arrive uncompressed.
                force_identity_encoding: self.force_identity_encoding
                    || !matches!(reply_rewrite, ReplyRewrite::None),
                route: self.route,
                plan: &self.plan,
                native_messages: false,
                reply_rewrite,
            },
        };
        Ok(attempt)
    }

    /// A chat attempt on a provider that rejects `prompt_cache_key` never carries it, whether the
    /// caller or the hub set it. Other providers and endpoints keep it.
    fn drops_prompt_cache_key(&self, state: &AppState, sent_id: &ModelId) -> bool {
        self.boundary.is_none()
            && bare_path(self.upstream_path).ends_with(CHAT_ENDPOINT)
            && rejects_prompt_cache_key(state, sent_id)
    }

    /// The `prompt_cache_key` hint: the caller's session id, for Copilot or any upstream that is not this machine.
    fn prompt_key_hint(&self, state: &AppState, sent_id: &ModelId) -> Option<CacheHint> {
        let remote = state
            .config()
            .profile(&sent_id.profile)
            .is_some_and(|profile| profile.copilot.is_some() || !profile.is_local());
        remote
            .then(|| claude_code_session_id(&self.headers))
            .flatten()
            .map(CacheHint::PromptKey)
    }

    /// Selects breakpoints for Messages and supported Claude chat routes, or a session cache key.
    fn cache_hint(&self, state: &AppState, sent_id: &ModelId) -> Option<CacheHint> {
        let path = bare_path(self.upstream_path);
        if path.ends_with(MESSAGES_ENDPOINT) {
            return Some(CacheHint::Anthropic);
        }
        let chat = path.ends_with(CHAT_ENDPOINT);
        if self.route == RouteKind::OpenAi
            && matches!(path, CHAT_ENDPOINT | ANTHROPIC_UPSTREAM_PATH)
            && bedrock_chat_cache_profile(state, sent_id)
        {
            let model = sent_id
                .model
                .strip_prefix("bedrock/")
                .unwrap_or(&sent_id.model);
            if (model.starts_with("claude-") || model.starts_with("anthropic.claude-"))
                && !is_copilot_profile(state, sent_id)
            {
                return Some(CacheHint::BedrockChat);
            }
        }
        if self.route == RouteKind::OpenAi
            && sent_id.model.starts_with("azure/")
            && (chat || path.ends_with(RESPONSES_ENDPOINT))
        {
            return Some(CacheHint::StreamKey(claude_code_session_id(&self.headers)));
        }
        if chat && sent_id.model.starts_with(CLAUDE_MODEL_PREFIX) {
            return is_copilot_profile(state, sent_id).then_some(CacheHint::CopilotChat);
        }
        (chat || path.ends_with(RESPONSES_ENDPOINT))
            .then(|| self.prompt_key_hint(state, sent_id))
            .flatten()
    }

    /// True for a chat-completions request that must go to `/responses`: a Copilot model that
    /// serves only `/responses`, or an affected Azure model with function tools and reasoning.
    fn bridges_chat_completions(&self, state: &AppState, sent_id: &ModelId, chat: &Value) -> bool {
        self.native.is_none()
            && bare_path(self.upstream_path).ends_with(CHAT_ENDPOINT)
            && (serves_only_responses(state, sent_id) || azure_tools_need_responses(sent_id, chat))
    }

    /// The chat-completions request as a Responses request, for a Responses-only
    /// Copilot model. A feature the Responses API cannot carry is an error, not a drop.
    fn chat_responses_attempt(
        &self,
        chat: &Value,
        state: &AppState,
        sent_id: &ModelId,
        model_id: &ModelId,
    ) -> Result<Attempt<'_>, String> {
        let (responses_body, names) = responses_chat::chat_to_responses(chat)?;
        let hint = match self.cache_hint(state, sent_id) {
            _ if responses_body.get("prompt_cache_key").is_some() => None,
            Some(CacheHint::StreamKey(session)) => {
                prompt_cache::stream_prompt_key(chat, session.as_deref()).map(CacheHint::PromptKey)
            }
            Some(key @ CacheHint::PromptKey(_)) => Some(key),
            _ => self.prompt_key_hint(state, sent_id),
        };
        let include_usage = chat
            .pointer("/stream_options/include_usage")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        Ok(Attempt {
            path: UpstreamPath::Verbatim(RESPONSES_ENDPOINT),
            headers: &self.headers,
            body: json_for_attempt(&responses_body, self.original, sent_id, &[], hint.as_ref()),
            force_identity_encoding: true,
            route: RouteKind::OpenAi,
            plan: &self.passthrough_plan,
            native_messages: false,
            reply_rewrite: ReplyRewrite::ChatFromResponses {
                served_model: model_id.qualified(),
                names,
                include_usage,
            },
        })
    }

    /// The Anthropic request as a Responses request, for a Copilot model that
    /// serves neither `/v1/messages` nor `/chat/completions`.
    fn responses_attempt(
        &self,
        anthropic_body: &Value,
        state: &AppState,
        sent_id: &ModelId,
        model_id: &ModelId,
    ) -> Attempt<'_> {
        let (responses_body, names) = anthropic::responses_request::to_responses(anthropic_body);
        Attempt {
            path: UpstreamPath::Verbatim(RESPONSES_ENDPOINT),
            headers: &self.headers,
            body: json_for_attempt(
                &responses_body,
                self.original,
                sent_id,
                &[],
                self.prompt_key_hint(state, sent_id).as_ref(),
            ),
            force_identity_encoding: true,
            route: RouteKind::OpenAi,
            plan: &self.passthrough_plan,
            native_messages: false,
            reply_rewrite: ReplyRewrite::AnthropicFromResponses {
                served_model: model_id.qualified(),
                names,
            },
        }
    }

    /// The upstream path and body Copilot Auto routes on. The Anthropic route
    /// offers its own body for `/v1/messages`, which a Claude pick serves natively.
    fn auto_input(&self) -> (&str, &Value) {
        match &self.native {
            Some((anthropic_body, _)) => (MESSAGES_ENDPOINT, anthropic_body),
            None => (
                UpstreamPath::Strip(self.upstream_path).as_str(),
                self.json_body.as_ref().unwrap_or(&NO_BODY),
            ),
        }
    }
}

/// The Auto tier a `<profile>/auto` or `<profile>/auto-<tier>` request routed on.
const HEADER_AUTO_TIER: &str = "x-llm-hub-auto-tier";

/// The model sent in place of `<profile>/auto` or `<profile>/auto-<tier>`, its
/// Copilot session token, and the values of the Auto response headers.
struct AutoPick {
    model_id: ModelId,
    session_token: Option<String>,
    tier: AutoTier,
    /// Auto's own choice, as a qualified id.
    pick: String,
    /// Header-safe: the swap reason, else Auto's selection reason, else `auto`.
    reason: String,
    /// The effort sent with `model_id`.
    effort: Option<EffortLevel>,
    /// The selection event each dispatch of this pick starts from.
    template: SelectionEvent,
}

/// Resolves a Copilot `<profile>/auto[-<tier>]` through Copilot Auto and logs the decision.
/// Any other model returns `None` before any lookup.
async fn resolve_auto(
    state: &AppState,
    bodies: &AttemptBodies<'_>,
    model_id: &ModelId,
) -> Option<AutoPick> {
    let tier = AutoTier::from_model(&model_id.model)?;
    let config = state.config();
    let profile = config.profile(&model_id.profile).filter(|p| p.enabled)?;
    let auth = profile.copilot.as_ref()?;
    let client = state.client(&profile.name)?;
    let (bearer, api_base) = match state
        .copilot_sessions()
        .get(&client, &profile.name, auth)
        .await
    {
        Ok(session) => session,
        Err(e) => {
            tracing::warn!("profile {}: Copilot Auto has no session: {e}", profile.name);
            return None;
        }
    };
    let api_base = api_base.unwrap_or_else(|| profile.base_url.clone());
    let (path, body) = bodies.auto_input();
    let catalog = state.copilot_catalog(&profile.name);
    let upstream = AutoUpstream {
        client: &client,
        profile: &profile.name,
        bearer: &bearer,
        api_base: &api_base,
    };
    let input = AutoInput {
        tier,
        path,
        body,
        prompt_bytes: bodies.original.len(),
        catalog: &catalog,
        default_model: default_auto_model(&catalog, path),
    };
    let route = state.copilot_auto().route(&upstream, &input).await;
    let model_id = ModelId {
        profile: profile.name.clone(),
        model: advertised_bare_id(profile, &route.model),
        window: None,
    };
    let auto_pick = ModelId {
        profile: profile.name.clone(),
        model: advertised_bare_id(profile, &route.auto_pick),
        window: None,
    }
    .qualified();
    let reason = route
        .swap_reason
        .as_deref()
        .or(route.selection_reason.as_deref())
        .unwrap_or("auto");
    let reason = header_safe(reason, AUTO_REASON_HEADER_MAX_CHARS);
    let log = state.selection_log();
    let template = SelectionEvent {
        worker: claude_code_session_id(&bodies.headers)
            .map(|raw| log.scope_key(ScopeKind::Worker, &raw)),
        selector: Some(model_id.qualified()),
        tier: Some(tier.as_str().to_owned()),
        reason: Some(
            if route.swap_reason.is_some() {
                "swapped"
            } else {
                "auto_pick"
            }
            .to_owned(),
        ),
        ..SelectionEvent::new(
            SelectionStage::Solver,
            SelectionState::Selected,
            model_id.qualified(),
        )
    };
    let decision = AutoDecision {
        ts_ms: now_ms(),
        session: claude_code_session_id(&bodies.headers),
        profile: profile.name.clone(),
        auto_pick: auto_pick.clone(),
        model: model_id.qualified(),
        swap_reason: route.swap_reason,
        complexity: route.complexity,
        selection_reason: route.selection_reason,
        turn: route.turn,
        estimated_prompt_tokens: route.estimated_prompt_tokens,
        effort: route.effort.map(|level| level.as_str().to_owned()),
    };
    state
        .copilot_auto()
        .decisions()
        .record(TieredDecision { decision, tier });
    Some(AutoPick {
        model_id,
        session_token: route.session_token,
        tier,
        pick: auto_pick,
        reason,
        effort: route.effort,
        template,
    })
}

/// The session the caller named: the hub's header (also set from the `/s/{session}/v1/` path or a
/// generic source by [`session_source::with_fallback`]), else Claude Code's. See `session_source`.
fn claude_code_session_id(headers: &HeaderMap) -> Option<String> {
    session_source::explicit(headers)
}

fn valid_identifier(value: &[u8], max_len: usize) -> bool {
    (1..=max_len).contains(&value.len())
        && value
            .iter()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
}

fn task_id(headers: &HeaderMap) -> Option<String> {
    let value = headers.get(HEADER_TASK_ID)?.as_bytes();
    valid_identifier(value, TASK_ID_MAX_LEN).then(|| String::from_utf8_lossy(value).into_owned())
}

fn traceparent(headers: &HeaderMap) -> Option<String> {
    let value = headers.get(HEADER_TRACEPARENT)?.to_str().ok()?;
    let mut parts = value.split('-');
    let version = parts.next()?;
    let trace_id = parts.next()?;
    let parent_id = parts.next()?;
    let flags = parts.next()?;
    if parts.next().is_some()
        || version.len() != 2
        || version == "ff"
        || trace_id.len() != 32
        || trace_id.bytes().all(|b| b == b'0')
        || parent_id.len() != 16
        || parent_id.bytes().all(|b| b == b'0')
        || flags.len() != 2
        || ![version, trace_id, parent_id, flags]
            .iter()
            .all(|part| part.bytes().all(|b| b.is_ascii_hexdigit()))
    {
        return None;
    }
    Some(value.to_ascii_lowercase())
}

/// The salted worker key for the caller's Claude Code session: the same value
/// `selection_events.worker` stores, so a request row joins to its selection events.
/// `None` without a valid session id.
fn worker_key(state: &AppState, headers: &HeaderMap) -> Option<String> {
    claude_code_session_id(headers)
        .map(|raw| state.selection_log().scope_key(ScopeKind::Worker, &raw))
}

/// `text` cut to `max_chars` characters, with every character outside
/// printable ASCII (0x20-0x7E) replaced by `?`, so it is always a valid header value.
fn header_safe(text: &str, max_chars: usize) -> String {
    text.chars()
        .take(max_chars)
        .map(|c| if (' '..='~').contains(&c) { c } else { '?' })
        .collect()
}

/// The model a failed Auto route falls back to: the first catalog model that
/// serves the endpoint of `path`.
fn default_auto_model<'c>(catalog: &'c [Value], path: &str) -> &'c str {
    let endpoint = bare_path(path);
    catalog
        .iter()
        .filter(|entry| {
            entry
                .get("supported_endpoints")
                .and_then(Value::as_array)
                .is_some_and(|list| list.iter().any(|e| e.as_str() == Some(endpoint)))
        })
        .find_map(|entry| entry.get("id").and_then(Value::as_str))
        .unwrap_or(COPILOT_AUTO_MODEL)
}

/// Renders the winning upstream response for the client-facing API shape.
///
/// The SSE decision is the upstream's content-type, not the request's `stream`
/// flag: an upstream that answers a streaming request with a JSON error must be
/// translated as a message, not fed to the SSE machinery.
#[allow(
    clippy::too_many_arguments,
    reason = "Fourteen inputs, each a separate piece of one delivery"
)]
async fn deliver(
    state: &AppState,
    response: reqwest::Response,
    model_id: &ModelId,
    attempts_trail: &[String],
    started: Instant,
    attempt: &Attempt<'_>,
    client_path: &str,
    client: Option<String>,
    worker: Option<String>,
    session_id: Option<String>,
    commit: Option<SmartAutoCommit>,
    selection: Option<SelectionEvent>,
    prompt_body: Option<Bytes>,
    routed_by: String,
    keep_warm: Option<KeepWarmLease>,
    request_state: Option<Arc<Extensions>>,
    metadata: RequestMetadata,
) -> Response {
    let (route, plan, upstream_path) = (attempt.route, attempt.plan, attempt.path.as_str());
    let is_sse = is_event_stream(&response);
    // The Anthropic non-stream translation is the one body the hub buffers in
    // full; everything else streams through a `BodyTransform` (or, in the
    // common case, through nothing at all).
    let mut out = if route == RouteKind::Anthropic && !is_sse {
        build_anthropic_response(
            state,
            response,
            client_path,
            upstream_path,
            model_id,
            attempts_trail,
            started,
            plan,
            client,
            worker,
            session_id.clone(),
            commit,
            selection,
            prompt_body,
            routed_by,
            request_state,
            metadata,
        )
        .await
    } else {
        let transform = transforms::response_transform(route, plan, &model_id.qualified(), is_sse);
        build_response(
            state,
            response,
            client_path,
            upstream_path,
            model_id,
            attempts_trail,
            started,
            transform,
            client,
            worker,
            session_id,
            commit,
            selection,
            prompt_body,
            routed_by,
            keep_warm,
            request_state,
            metadata,
        )
    };
    if let Some(applied) = plan.header_value() {
        insert_header(out.headers_mut(), HEADER_TRANSFORMS, &applied);
    }
    out
}

/// True when the attempt is a chat-completions call whose answer review can read.
fn review_applies(attempt: &Attempt<'_>) -> bool {
    !attempt.native_messages && attempt.path.as_str().ends_with(CHAT_ENDPOINT)
}

/// True when the request's prompt shape is recorded: an Anthropic Messages or a chat-completions
/// body, the two shapes `PromptShape::from_body` reads.
fn records_prompt_shape(route: RouteKind, client_path: &str) -> bool {
    route == RouteKind::Anthropic || client_path.ends_with(CHAT_ENDPOINT)
}

/// True for a Responses call; the `OpenAI` route keeps the client's `/v1` prefix in its endpoint.
fn is_responses_endpoint(endpoint: &str) -> bool {
    endpoint.trim_start_matches("/v1") == RESPONSES_ENDPOINT
}

/// The reason a `review_failed` selection event carries for a review that ended on `reason`.
fn review_failed_reason(reason: &str) -> String {
    format!("review_failed: {reason}")
}

/// The same request body with streaming off, so review reads the whole answer before replying.
fn non_streaming(body: Bytes) -> Bytes {
    let Ok(mut value) = serde_json::from_slice::<Value>(&body) else {
        return body;
    };
    if let Some(object) = value.as_object_mut() {
        object.insert("stream".to_owned(), Value::Bool(false));
        object.remove("stream_options");
    }
    match serde_json::to_vec(&value) {
        Ok(encoded) => Bytes::from(encoded),
        Err(_) => body,
    }
}

/// Buffers a chat-completions answer, reviews it through `ReviewOrchestrator`, and sends the final
/// reply once: a JSON body, or SSE re-emitted in the client's protocol when the client streams.
#[allow(
    clippy::too_many_arguments,
    clippy::too_many_lines,
    reason = "The review path threads one request's state; a split would pass the same set again"
)]
async fn review_deliver(
    state: &AppState,
    response: reqwest::Response,
    solver: &ModelId,
    attempts_trail: &[String],
    started: Instant,
    route: RouteKind,
    plan: &SmartAutoPlan,
    streams: bool,
    client: Option<String>,
    worker: Option<String>,
    session_id: Option<String>,
    commit: Option<SmartAutoCommit>,
    selection: Option<SelectionEvent>,
    routed_by: String,
    request_state: Option<Arc<Extensions>>,
    metadata: RequestMetadata,
) -> Result<Response, AppError> {
    let Some(graph) = plan.review.as_ref() else {
        return Err(AppError::UpstreamUnavailable(
            "review was not planned for this route".to_owned(),
        ));
    };
    let status = response.status().as_u16();
    let solve_reply = async {
        // The whole reply is read even past the byte cap: the orchestrator charges it, finds the budget
        // spent, and delivers it unreviewed.
        let raw = response
            .bytes()
            .await
            .map_err(|e| StageError::Upstream(format!("read error: {e}")))?;
        let mut completion: Value =
            serde_json::from_slice(&raw).map_err(|e| StageError::Malformed(e.to_string()))?;
        SplitChoices::merge(&mut completion);
        Ok::<StageReply, StageError>(StageReply {
            completion,
            bytes: raw.len() as u64,
        })
    };
    let transport = StageClient::new(state.clone());
    let evidence = ReviewEvidence {
        task: plan.task.as_deref(),
    };
    let outcome = match ReviewOrchestrator::run(
        solve_reply,
        solver,
        graph,
        &transport,
        evidence,
        std::future::pending::<()>(),
    )
    .await
    {
        Ok(outcome) => outcome,
        Err(error) => {
            if let Some(event) = &selection {
                state.selection_log().record(SelectionEvent {
                    status: Some(status),
                    reason: Some(review_failed_reason(error.reason())),
                    ..event.in_state(SelectionState::Rejected)
                });
            }
            return Err(AppError::UpstreamUnavailable(format!(
                "review failed: {}",
                error.reason()
            )));
        }
    };
    if outcome.aborted {
        return Err(AppError::UpstreamUnavailable(
            "review was aborted".to_owned(),
        ));
    }
    if let Some(event) = &selection {
        for stage in outcome
            .stages
            .iter()
            .filter(|stage| stage.stage != SelectionStage::Solver)
        {
            state.selection_log().record(SelectionEvent {
                stage: stage.stage,
                model: stage.model.clone(),
                reason: stage
                    .reason
                    .map(str::to_owned)
                    .or_else(|| event.reason.clone()),
                tokens_in: reported(stage.usage.tokens_in),
                tokens_out: reported(stage.usage.tokens_out),
                cache_read_tokens: reported(stage.usage.cache_read),
                cache_write_tokens: reported(stage.usage.cache_write),
                ..event.in_state(stage.state)
            });
        }
        if outcome.rejected {
            state.selection_log().record(SelectionEvent {
                status: Some(status),
                reason: Some(ReviewOrchestrator::REASON_DRAFT_REJECTED.to_owned()),
                ..event.in_state(SelectionState::Rejected)
            });
        } else if let Some(reason) = outcome.review_failed {
            state.selection_log().record(SelectionEvent {
                reason: Some(review_failed_reason(reason)),
                ..event.in_state(SelectionState::Completed)
            });
        }
        if let Some(code) = review_outcome_code(outcome.rejected, outcome.review_failed.is_some())
            && let Some(attempt) = event.attempt.clone()
        {
            save_outcome_later(
                state,
                attempt,
                event.worker.clone(),
                AttemptOutcome {
                    code,
                    source: OutcomeSource::Review,
                },
            );
        }
    }

    let usage = outcome.completion.get("usage");
    let count = |pointer: &str| {
        usage
            .and_then(|usage| usage.pointer(pointer))
            .and_then(Value::as_u64)
            .unwrap_or(0)
    };
    let (attempt, role) = outcome_attempt(selection.as_ref());
    let (data_policy, served_provider, source) = outcome_provider_fields(state, &solver.profile);
    let reviewed_outcome = RequestOutcome {
        profile: solver.profile.clone(),
        model_key: outcome.served.qualified(),
        status,
        ts_ms: 0,
        latency_ms: crate::utils::time::elapsed_ms(started),
        ttft_ms: None,
        tokens_in: count("/prompt_tokens"),
        tokens_out: count("/completion_tokens"),
        cache_read_tokens: count("/prompt_tokens_details/cached_tokens"),
        cache_write_tokens: usage.map_or(0, crate::services::stats::cache_write_in),
        uncached_input_tokens: None,
        error: None,
        client,
        session_id,
        worker,
        routed_by: Some(routed_by),
        attempt,
        role,
        data_policy,
        served_provider,
        traceparent: metadata.traceparent,
        task_id: metadata.task_id,
        source,
    };
    if let Some(mut commit) = commit {
        commit.prefix_tokens =
            reviewed_outcome.cache_read_tokens + reviewed_outcome.cache_write_tokens;
        commit.apply(state);
    }
    if let Some(attempt) = selection.as_ref().and_then(|event| event.attempt.clone()) {
        let state_for_text = state.clone();
        let completion = outcome.completion.clone();
        tokio::spawn(async move {
            let raw = serde_json::to_vec(&completion).unwrap_or_default();
            save_answer(&state_for_text, &attempt, &raw);
        });
    }
    finish_selection(state, selection, &reviewed_outcome, None);
    state.record_outcome(&reviewed_outcome, request_state.as_ref());
    state.publish_live(&reviewed_outcome);
    if let Some(store) = state.store()
        && let Err(e) = store.record(&reviewed_outcome)
    {
        tracing::warn!("store record failed: {e}");
    }

    let served = outcome.served.clone();
    let message = match route {
        RouteKind::OpenAi => outcome.completion,
        RouteKind::Anthropic => {
            let raw = serde_json::to_vec(&outcome.completion)
                .map_err(|e| AppError::UpstreamUnavailable(format!("review reply: {e}")))?;
            let rendered = anthropic::response::to_anthropic(status, &raw, &served.qualified());
            serde_json::from_slice::<Value>(&rendered)
                .map_err(|e| AppError::UpstreamUnavailable(format!("review reply: {e}")))?
        }
    };
    let (content_type, body) = if streams {
        let protocol = match route {
            RouteKind::OpenAi => ReplyProtocol::OpenAiChat,
            RouteKind::Anthropic => ReplyProtocol::AnthropicMessage,
        };
        (
            "text/event-stream",
            BufferedReplyStream::render(protocol, &message)?,
        )
    } else {
        let encoded = serde_json::to_vec(&message)
            .map_err(|e| AppError::UpstreamUnavailable(format!("review reply: {e}")))?;
        ("application/json", Bytes::from(encoded))
    };
    let mut out = Response::builder()
        .status(StatusCode::OK)
        .header(axum::http::header::CONTENT_TYPE, content_type)
        .body(Body::from(body))
        .map_err(|e| AppError::UpstreamUnavailable(format!("review reply: {e}")))?;
    insert_header(out.headers_mut(), HEADER_SERVED_MODEL, &served.qualified());
    insert_header(
        out.headers_mut(),
        HEADER_ATTEMPTS,
        &attempts_trail.join(", "),
    );
    Ok(out)
}

async fn attempt_single(
    state: &AppState,
    method: Method,
    path_and_query: &str,
    headers: &HeaderMap,
    body: Bytes,
    model_id: &ModelId,
    attempt_timeout: Option<Duration>,
) -> Result<Response, AppError> {
    let started = Instant::now();
    let trail = vec![model_id.qualified()];
    let upstream_path = UpstreamPath::Strip(path_and_query);
    let sender = AttemptSender {
        state,
        method: &method,
        path: upstream_path,
        headers,
        model_id,
        attempt_timeout,
        force_identity_encoding: false,
        session_token: None,
        deadline: None,
        key: None,
    };
    let response = sender
        .send(body)
        .await
        .map_err(AppError::UpstreamUnavailable)?;
    Ok(build_response(
        state,
        response,
        bare_path(path_and_query),
        upstream_path.as_str(),
        model_id,
        &trail,
        started,
        None,
        client_signature(headers),
        worker_key(state, headers),
        claude_code_session_id(headers),
        None,
        None,
        None,
        ROUTED_BY_PINNED.to_owned(),
        None,
        None,
        RequestMetadata {
            traceparent: traceparent(headers),
            task_id: task_id(headers),
        },
    ))
}

/// Sends one non-streaming chat-completions body to the concrete model `sent_id` through its
/// pooled client and existing auth. Review stages use it, so they never open a second path.
pub(crate) async fn send_stage(
    state: &AppState,
    sent_id: &ModelId,
    body: Bytes,
) -> Result<reqwest::Response, String> {
    let mut headers = HeaderMap::new();
    headers.insert(
        axum::http::header::CONTENT_TYPE,
        HeaderValue::from_static("application/json"),
    );
    let method = Method::POST;
    let sender = AttemptSender {
        state,
        method: &method,
        path: UpstreamPath::Strip(STAGE_CHAT_PATH),
        headers: &headers,
        model_id: sent_id,
        attempt_timeout: None,
        force_identity_encoding: true,
        session_token: None,
        deadline: None,
        key: None,
    };
    let response = sender.send(body).await?;
    Ok(if may_reply_natively(state, STAGE_CHAT_PATH, sent_id) {
        repair_native_reply(response)
    } else {
        response
    })
}

fn parse_model_or_400(config: &crate::configs::HubConfig, raw: &str) -> Result<ModelId, AppError> {
    let Some(id) = ModelId::parse(raw) else {
        let profiles: Vec<&str> = config.profiles.iter().map(|p| p.name.as_str()).collect();
        return Err(AppError::BadRequest(format!(
            "model must be <profile>/<model>; got \"{raw}\". valid profiles: {}",
            profiles.join(", ")
        )));
    };
    if config.excludes_qualified(&id.qualified()) {
        return Err(AppError::NotFound(format!(
            "model \"{}\" is excluded from profile {}",
            id.model, id.profile
        )));
    }
    Ok(id)
}

/// [`parse_model_or_400`] after resolving a model alias to its concrete target.
fn parse_model_or_alias(state: &AppState, raw: &str) -> Result<ModelId, AppError> {
    let resolved = state.resolve_alias(raw).unwrap_or_else(|| raw.to_owned());
    parse_model_or_400(&state.config(), &resolved)
}

/// Q3 decision: ask upstreams for the usage chunk on streams so token stats
/// work, unless the caller already set `stream_options` themselves.
fn inject_stream_usage(json_body: &mut Option<Value>) {
    let Some(Value::Object(obj)) = json_body else {
        return;
    };
    let is_stream = obj.get("stream").and_then(Value::as_bool).unwrap_or(false);
    if !is_stream || obj.contains_key("stream_options") {
        return;
    }
    obj.insert(
        "stream_options".into(),
        serde_json::json!({ "include_usage": true }),
    );
}

fn multipart_boundary(headers: &HeaderMap) -> Option<String> {
    headers
        .get("content-type")
        .and_then(|v| v.to_str().ok())
        .and_then(multipart_model::boundary)
}

fn requested_model(
    json_body: Option<&Value>,
    body: &Bytes,
    multipart_boundary: Option<&str>,
) -> Option<String> {
    match multipart_boundary {
        Some(boundary) => multipart_model::model_field(body, boundary),
        None => json_body
            .and_then(|v| v.get("model"))
            .and_then(Value::as_str)
            .map(str::to_string),
    }
}

fn body_for_attempt(
    json_body: Option<&Value>,
    original: &Bytes,
    multipart_boundary: Option<&str>,
    model_id: &ModelId,
    hint: Option<&CacheHint>,
    drop_prompt_cache_key: bool,
) -> Bytes {
    if let Some(boundary) = multipart_boundary {
        return multipart_model::with_model_field(original, boundary, &model_id.model)
            .unwrap_or_else(|| original.clone());
    }
    let Some(json) = json_body else {
        return original.clone();
    };
    build_attempt_json(json, original, model_id, &[], hint, drop_prompt_cache_key)
}

/// `json` sent to `model_id`, without the `rejected` fields.
fn json_for_attempt(
    json: &Value,
    original: &Bytes,
    model_id: &ModelId,
    rejected: &[BodyField],
    hint: Option<&CacheHint>,
) -> Bytes {
    build_attempt_json(json, original, model_id, rejected, hint, false)
}

fn build_attempt_json(
    json: &Value,
    original: &Bytes,
    model_id: &ModelId,
    rejected: &[BodyField],
    hint: Option<&CacheHint>,
    drop_prompt_cache_key: bool,
) -> Bytes {
    let mut attempt = json.clone();
    if let Some(hint) = hint {
        hint.apply(&mut attempt);
    }
    if let Some(obj) = attempt.as_object_mut() {
        obj.insert("model".into(), Value::String(model_id.model.clone()));
        if drop_prompt_cache_key {
            obj.remove("prompt_cache_key");
        }
    }
    for field in rejected {
        field.strip(&mut attempt);
    }
    Bytes::from(serde_json::to_vec(&attempt).unwrap_or_else(|_| original.to_vec()))
}

fn reject_peer_html(
    profile: &ProfileConfig,
    path: &str,
    response: &reqwest::Response,
) -> Result<(), String> {
    if profile.peer.is_some() && crate::services::peer::is_html_response(response) {
        return Err(crate::services::peer::html_response_message(path));
    }
    Ok(())
}

/// Sends one attempt's body, or a replacement for it, to the attempt's upstream.
struct AttemptSender<'a> {
    state: &'a AppState,
    method: &'a Method,
    path: UpstreamPath<'a>,
    headers: &'a HeaderMap,
    model_id: &'a ModelId,
    attempt_timeout: Option<Duration>,
    /// Set whenever the hub reads the reply itself: `reqwest` has no decoders, so the
    /// caller's `accept-encoding` is replaced (not appended to) with `identity`.
    force_identity_encoding: bool,
    session_token: Option<&'a str>,
    /// When the fallback chain runs out of time. Each send waits at most until then.
    deadline: Option<Instant>,
    /// The key the quota store approved for this attempt.
    key: Option<usize>,
}

impl<'a> AttemptSender<'a> {
    fn with_deadline(self, deadline: Option<Instant>) -> Self {
        AttemptSender { deadline, ..self }
    }

    fn with_key(self, key: Option<usize>) -> Self {
        AttemptSender { key, ..self }
    }

    fn for_attempt(
        state: &'a AppState,
        method: &'a Method,
        attempt: &Attempt<'a>,
        model_id: &'a ModelId,
        attempt_timeout: Option<Duration>,
        session_token: Option<&'a str>,
    ) -> Self {
        AttemptSender {
            state,
            method,
            path: attempt.path,
            headers: attempt.headers,
            model_id,
            attempt_timeout,
            force_identity_encoding: attempt.force_identity_encoding,
            session_token,
            deadline: None,
            key: None,
        }
    }

    /// Sends the attempt, and gives up with `timeout` when the chain deadline passes first.
    async fn send(&self, body: Bytes) -> Result<reqwest::Response, String> {
        let Some(ends) = self.deadline else {
            return self.send_unbounded(body).await;
        };
        tokio::time::timeout(
            ends.saturating_duration_since(Instant::now()),
            self.send_unbounded(body),
        )
        .await
        .map_err(|_| "timeout".to_string())?
    }

    /// Sends once. A transport failure records the provider span here; an answer records it when its body ends.
    async fn send_unbounded(&self, body: Bytes) -> Result<reqwest::Response, String> {
        let started = Instant::now();
        let result = self.send_unbounded_inner(body).await;
        if let (Err(reason), Some(route)) = (&result, apm::current()) {
            let outcome = if is_timeout_reason(reason) {
                apm::Outcome::Timeout
            } else {
                apm::Outcome::Error
            };
            apm::finish(
                route.child(),
                apm::OP_PROVIDER,
                outcome,
                &self.model_id.qualified(),
                started,
            );
        }
        result
    }

    async fn send_unbounded_inner(&self, body: Bytes) -> Result<reqwest::Response, String> {
        let state = self.state;
        let config = state.config();
        let profile = config
            .profile(&self.model_id.profile)
            .ok_or_else(|| format!("unknown profile: {}", self.model_id.profile))?;
        if !profile.enabled {
            return Err(format!("profile disabled: {}", profile.name));
        }
        let client = state.client(&profile.name).ok_or("no client for profile")?;
        let active = state.managed().ensure_running_active(profile).await?;
        let lease =
            match LocalModel::acquire(state.local_pool(), profile, &self.model_id.model).await? {
                LocalModel::NotLocal => None,
                LocalModel::Leased(lease) => Some(lease),
                LocalModel::NoRoom(message) => return Ok(local_no_room(&message)),
            };
        let api_base = lease.as_ref().map(local_api_base);
        // llama.cpp keeps one KV cache per slot, so a stream must keep its slot. mistral.rs
        // needs no hint: its prefix cache (`prefix_cache_n`, on by default) matches any
        // request's tokens, and its `session_id` field is an agentic-session key, not a cache key.
        let body = match lease.as_ref() {
            Some(lease) if bare_path(self.path.as_str()).ends_with(CHAT_ENDPOINT) => {
                match lease.llama_slots() {
                    Some(slots) => {
                        let session = claude_code_session_id(self.headers);
                        prompt_cache::llama_slot_hints(&body, session.as_deref(), slots)
                            .map_or(body, Bytes::from)
                    }
                    None => body,
                }
            }
            _ => body,
        };

        let upstream = UpstreamRequest {
            state,
            client: &client,
            profile,
            api_base: api_base.as_deref(),
            method: self.method,
            upstream_path: self.path.as_str(),
            headers: self.headers,
            force_identity_encoding: self.force_identity_encoding,
            timeout: shorter(
                self.attempt_timeout
                    .or(profile.timeout_ms.map(Duration::from_millis)),
                self.deadline
                    .map(|ends| ends.saturating_duration_since(Instant::now())),
            ),
            session_token: self.session_token,
            key: self.key,
        };
        let (response, copilot_bearer) = upstream.send(body.clone()).await?;
        let served_key = served_key_of(profile, copilot_bearer.as_deref());
        note_quota(state, profile, self.model_id, served_key, &response);
        let rejected = upstream_auth::invalidate_if_unauthorized(
            state,
            &profile.name,
            response.status(),
            copilot_bearer.as_deref(),
        )
        .await;
        let mut response = if rejected {
            upstream.send(body).await?.0
        } else {
            response
        };
        if let Some(key) = served_key {
            response.extensions_mut().insert(ServedKey(key));
        }
        reject_peer_html(profile, self.path.as_str(), &response)?;
        if let Some(lease) = lease.as_ref() {
            lease.record_status(response.status());
        }
        Ok(match (lease, active) {
            (None, None) => response,
            (lease, active) => hold_lease(response, (lease, active)),
        })
    }
}

/// The key index that served an attempt, carried on its response.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct ServedKey(usize);

/// Reads the quota store before an attempt. `None`: send. `Some(zero)`: skip this model (another
/// attempt follows). `Some(wait)`: a short wait, then send. The last attempt is always sent.
/// The second value is the key the quota store approved, which the attempt must use.
fn quota_gate(
    state: &AppState,
    model_id: &ModelId,
    bodies: &AttemptBodies<'_>,
    has_next: bool,
    trail: &mut Vec<String>,
) -> (Option<Duration>, Option<usize>) {
    let keys = state
        .config()
        .profile(&model_id.profile)
        .map_or(1, |profile| profile.keys().len().max(1));
    let est = u64::try_from(bodies.original.len() / 4).unwrap_or(0);
    let now = crate::services::store::now_ms();
    let first_key = if keys > 1 {
        state
            .key_pool()
            .pick(&model_id.profile, keys, Instant::now())
    } else {
        0
    };
    let (verdict, key) = state.quota().verdict_with_key(
        &model_id.profile,
        &model_id.model,
        keys,
        first_key,
        est,
        now,
    );
    match verdict {
        crate::services::quota::Verdict::Smooth(wait) => (Some(wait), None),
        crate::services::quota::Verdict::Skip { reason, .. } if has_next => {
            tracing::info!(model = %model_id.qualified(), %reason, "quota skip");
            trail.push(format!("{}=quota-skip", model_id.qualified()));
            (Some(Duration::ZERO), None)
        }
        crate::services::quota::Verdict::Go => (None, key),
        crate::services::quota::Verdict::Skip { .. } => (None, None),
    }
}

/// The index of the profile key a request was sent with, `None` for a single-key or Copilot profile.
fn served_key_of(profile: &ProfileConfig, bearer: Option<&str>) -> Option<usize> {
    bearer.and_then(|b| profile.keys().iter().position(|k| *k == b))
}

/// Feeds the quota store with the headers of one reply and counts a request against a test limit.
fn note_quota(
    state: &AppState,
    profile: &ProfileConfig,
    model_id: &ModelId,
    key: Option<usize>,
    response: &reqwest::Response,
) {
    let key = key.unwrap_or(0);
    let now = u64::try_from(unix_ms_now()).unwrap_or(0);
    let quota = state.quota();
    quota.observe_headers(&profile.name, key, &model_id.model, response.headers(), now);
    quota.count_test_request(&profile.name, &model_id.model, now);
}

/// How a request reaches the model of its profile when the hub serves that model itself.
enum LocalModel {
    /// The profile is not `KIND=local`; the request goes to the profile's base URL.
    NotLocal,
    /// The model process runs, and the lease keeps the pool from stopping it.
    Leased(Lease),
    /// The memory budget had no room for the model; the message says why.
    NoRoom(String),
}

impl LocalModel {
    /// Leases `model` of a local profile, and starts its process first when none runs.
    ///
    /// # Errors
    ///
    /// The pool's message when the model did not start. A failed start names the model log.
    async fn acquire(
        pool: &LocalPool,
        profile: &ProfileConfig,
        model: &str,
    ) -> Result<LocalModel, String> {
        if profile.local.is_none() {
            return Ok(LocalModel::NotLocal);
        }
        match pool.acquire(&profile.name, model).await {
            Ok(lease) => Ok(LocalModel::Leased(lease)),
            Err(reason) if LocalPool::is_no_room(&reason) => Ok(LocalModel::NoRoom(reason)),
            Err(reason) => Err(reason),
        }
    }
}

/// The API root of a leased local model process, which `UpstreamPath` paths are relative to.
fn local_api_base(lease: &Lease) -> String {
    format!("{}{LOCAL_API_ROOT}", lease.base_url())
}

/// `response` with a body that holds `lease` until the body ends or its reader drops it, so
/// the pool never stops a model that still streams.
fn hold_lease<L: Send + Sync + 'static>(
    mut response: reqwest::Response,
    lease: L,
) -> reqwest::Response {
    let (status, version) = (response.status(), response.version());
    let headers = std::mem::take(response.headers_mut());
    let chunks = Box::pin(response.bytes_stream());
    let held = futures_util::stream::unfold((chunks, lease), |(mut chunks, lease)| async move {
        let chunk = chunks.next().await?;
        Some((chunk, (chunks, lease)))
    });
    rebuilt_response(status, version, headers, reqwest::Body::wrap_stream(held))
}

/// The error body of a request whose local model found no room in the memory budget.
fn no_room_body(message: &str) -> String {
    serde_json::json!({ "error": { "message": message, "type": LOCAL_NO_ROOM_ERROR } }).to_string()
}

/// The 503 an attempt gets when the local memory budget has no room for its model.
fn local_no_room(message: &str) -> reqwest::Response {
    let mut headers = HeaderMap::new();
    headers.insert(
        axum::http::header::CONTENT_TYPE,
        HeaderValue::from_static(JSON_CONTENT_TYPE),
    );
    rebuilt_response(
        StatusCode::SERVICE_UNAVAILABLE,
        reqwest::Version::HTTP_11,
        headers,
        no_room_body(message),
    )
}

/// What the `attempt` phase needs to run again on a rebuilt body.
struct AttemptRephase<'a> {
    extensions: &'a crate::ext::ExtensionSet,
    target: AttemptTarget<'a>,
    headers: &'a HeaderMap,
}

/// Learns the fields a Copilot "Extra inputs are not permitted" 400 names, and the betas an
/// "unsupported beta header(s)" 400 names, and retries once without them. Any other response
/// comes back unchanged, with `None`. A retry returns the body it sent.
async fn retry_without_rejected_fields(
    bodies: &AttemptBodies<'_>,
    sender: &AttemptSender<'_>,
    response: reqwest::Response,
    rephase: AttemptRephase<'_>,
    ext_state: &mut Extensions,
) -> Result<(reqwest::Response, Option<Bytes>), String> {
    let (response, retried, stripped) =
        retry_rejection_once(bodies, sender, response, &rephase, ext_state).await?;
    // A field or beta retry can meet the signature 400 next. One more retry, at most.
    if retried.is_none() || stripped {
        return Ok((response, retried));
    }
    let (response, second, _) =
        retry_rejection_once(bodies, sender, response, &rephase, ext_state).await?;
    Ok((response, second.or(retried)))
}

/// One pass of [`retry_without_rejected_fields`]. The flag says the pass stripped thinking blocks.
async fn retry_rejection_once(
    bodies: &AttemptBodies<'_>,
    sender: &AttemptSender<'_>,
    response: reqwest::Response,
    rephase: &AttemptRephase<'_>,
    ext_state: &mut Extensions,
) -> Result<(reqwest::Response, Option<Bytes>, bool), String> {
    let compressed = is_compressed(response.headers());
    let large = response
        .content_length()
        .is_some_and(|length| length > MAX_REJECTION_BYTES);
    if response.status() != StatusCode::BAD_REQUEST || compressed || large {
        return Ok((response, None, false));
    }
    let (status, version, headers) = (
        response.status(),
        response.version(),
        response.headers().clone(),
    );
    // A chunked 400 has no length up front, so read it up to the cap.
    let mut chunks = response.bytes_stream();
    let mut read = Vec::new();
    while let Some(chunk) = chunks.next().await {
        read.extend_from_slice(&chunk.map_err(|e| format!("read error: {e}"))?);
        if read.len() as u64 > MAX_REJECTION_BYTES {
            let read = futures_util::stream::iter([Ok(Bytes::from(read))]);
            let body = reqwest::Body::wrap_stream(read.chain(chunks));
            return Ok((
                rebuilt_response(status, version, headers, body),
                None,
                false,
            ));
        }
    }
    let body = Bytes::from(read);
    let rejected = BodyField::rejected_in(&body);
    let betas = copilot_betas::rejected_in(&body);
    let bad_signature = anthropic::request::is_invalid_thinking_signature(&body);
    if rejected.is_empty() && betas.is_empty() && !bad_signature {
        return Ok((
            rebuilt_response(status, version, headers, body),
            None,
            false,
        ));
    }
    let (state, model_id) = (sender.state, sender.model_id);
    if !bad_signature {
        state.learn_unsupported_body_fields(&model_id.profile, &rejected);
    }
    // The send drops a learned beta from the header, so the retry goes out without it.
    state.learn_unsupported_betas(&model_id.profile, &betas);
    let rebuilt = bodies.for_model(state, model_id)?.body;
    // The rebuilt body has not seen the attempt phase, so its changes are applied again.
    let (_, retried) = extension_phases::attempt_phase(
        rephase.extensions,
        rephase.target,
        rephase.headers,
        rebuilt,
        ext_state,
    )
    .await
    .map_err(|e| e.message())?;
    // A signature from another conversation or model cannot be fixed, so the history loses
    // its thinking blocks and goes out once more.
    let retried = if bad_signature {
        anthropic::request::strip_thinking_bytes(&retried).unwrap_or(retried)
    } else {
        retried
    };
    let response = sender.send(retried.clone()).await?;
    Ok((response, Some(retried), bad_signature))
}

/// The first-byte limit for a streamed Smart Auto attempt on `profile`: the configured limit, or
/// the profile's own shorter timeout. `None` for a local server (managed or on this machine),
/// which may be loading a model, and for an unknown profile. A Copilot profile is remote. A long
/// prompt takes longer to read, so the limit grows with `prompt_tokens`, see [`prompt_scaled`].
fn first_byte_limit(config: &HubConfig, profile: &str, prompt_tokens: u64) -> Option<Duration> {
    let found = config.profile(profile)?;
    let limit = match found.first_byte_timeout_ms {
        Some(0) => return None,
        Some(own) => Duration::from_millis(own),
        None if found.copilot.is_none() && found.is_local() => return None,
        None => config.first_byte_timeout?,
    };
    let limit = prompt_scaled(limit, prompt_tokens);
    Some(
        found
            .timeout_ms
            .map_or(limit, |own| limit.min(Duration::from_millis(own))),
    )
}

/// `limit` plus one second per 10,000 prompt tokens over 50,000, at most twice `limit`.
fn prompt_scaled(limit: Duration, prompt_tokens: u64) -> Duration {
    let extra = Duration::from_secs(
        prompt_tokens.saturating_sub(FIRST_BYTE_SCALE_FROM_TOKENS) / FIRST_BYTE_TOKENS_PER_SECOND,
    );
    (limit + extra).min(limit * 2)
}

/// Whether an idle stream sent to `upstream_path` on `profile` may be kept warm: keep-warm is on
/// globally and for the profile, and the call is a chat, messages or responses call whatever the
/// provider. A local server is left out: its cache does not expire, and a ping would only keep
/// it busy. A Copilot profile is remote by definition.
fn keep_warm_allowed(config: &HubConfig, profile: &str, upstream_path: &str) -> bool {
    config.keep_warm.enabled
        && config
            .profile(profile)
            .is_some_and(|found| found.keep_warm && (found.copilot.is_some() || !found.is_local()))
        && ApiShape::from_upstream_path(upstream_path).is_some()
}

/// The keep-warm lease for an attempt on a session, when `keep_warm_allowed` says so.
fn keep_warm_lease(
    state: &AppState,
    attempt: &Attempt<'_>,
    model_id: &ModelId,
    worker: Option<&str>,
) -> Option<KeepWarmLease> {
    let Some(worker) = worker else {
        state.keep_warm().note(
            SkipEvent::new(SkipReason::NotKeptNoWorker, "", None, model_id)
                .bytes(attempt.body.len()),
        );
        return None;
    };
    keep_warm_allowed(&state.config(), &model_id.profile, attempt.path.as_str())
        .then(|| state.keep_warm().begin(worker))
}

/// Where a ping for `attempt` goes: the upstream path the request used and its API shape.
fn keep_warm_target(attempt: &Attempt<'_>) -> Option<PingTarget> {
    let path = attempt.path.as_str();
    Some(PingTarget {
        shape: ApiShape::from_upstream_path(path)?,
        path: path.to_owned(),
        beta: attempt.headers.get(HEADER_ANTHROPIC_BETA).cloned(),
        client_session: attempt.headers.get(CLIENT_SESSION).cloned(),
    })
}

fn keep_warm_headers(shape: ApiShape, beta: Option<HeaderValue>, copilot: bool) -> HeaderMap {
    let mut headers = HeaderMap::new();
    if let Some(beta) = beta {
        headers.insert(HEADER_ANTHROPIC_BETA, beta);
    }
    headers.insert(
        axum::http::header::CONTENT_TYPE,
        HeaderValue::from_static("application/json"),
    );
    if copilot {
        headers.insert(
            HEADER_X_INITIATOR,
            HeaderValue::from_static(INITIATOR_AGENT),
        );
    }
    match shape {
        ApiShape::Messages => with_anthropic_version(&headers),
        ApiShape::ChatCompletions | ApiShape::Responses => headers,
    }
}

/// `body` without the fields the profile's upstream is known to reject, as real attempts send it.
fn without_unsupported_fields(state: &AppState, model_id: &ModelId, body: Bytes) -> Bytes {
    let rejected = state.unsupported_body_fields(&model_id.profile);
    if rejected.is_empty() {
        return body;
    }
    let Ok(mut json) = serde_json::from_slice::<Value>(&body) else {
        return body;
    };
    for field in rejected.iter() {
        field.strip(&mut json);
    }
    serde_json::to_vec(&json).map_or(body, Bytes::from)
}

/// Sends one keep-warm ping to a stream's upstream. It is recorded as a keep-warm request, not a user request.
pub(crate) async fn send_keep_warm_ping(state: &AppState, ping: PingPlan) {
    let PingPlan {
        worker,
        stream_key,
        model_id,
        body,
        target,
    } = ping;
    let mut headers = keep_warm_headers(
        target.shape,
        target.beta,
        is_copilot_profile(state, &model_id),
    );
    if let Some(session) = target.client_session {
        headers.insert(CLIENT_SESSION, session);
    }
    let reply = send_internal(
        state,
        &model_id,
        UpstreamPath::Verbatim(&target.path),
        &headers,
        body,
        KEEP_WARM_CLIENT,
        Some(worker.clone()),
    )
    .await;
    let reason = if !reply.ok {
        Some(SkipReason::DroppedPingFailed)
    } else if model_id.model.starts_with("azure/") && azure_ping_missed(&reply.body) {
        Some(SkipReason::DroppedPingMiss)
    } else {
        None
    };
    state
        .keep_warm()
        .ping_finished(&worker, &stream_key, reason, reply.cost_usd);
}

fn azure_ping_missed(body: &[u8]) -> bool {
    let Ok(reply) = serde_json::from_slice::<Value>(body) else {
        return false;
    };
    let usage = &reply["usage"];
    [
        ("input_tokens", "input_tokens_details"),
        ("prompt_tokens", "prompt_tokens_details"),
    ]
    .iter()
    .any(|&(input, details)| {
        usage[input].as_u64().is_some_and(|n| n > 0)
            && usage[details]["cached_tokens"].as_u64() == Some(0)
    })
}

/// What one hub-initiated call returned.
#[derive(Debug)]
pub(crate) struct InternalReply {
    pub status: u16,
    pub body: Vec<u8>,
    /// A 2xx status and an upstream that ended cleanly.
    pub ok: bool,
    pub cost_usd: f64,
}

/// Sends `body` as a chat completion the hub itself starts, such as an insights analysis.
/// The request log records it under `client`, so its cost shows in usage and insights.
pub(crate) async fn send_internal_chat(
    state: &AppState,
    model_id: &ModelId,
    body: Bytes,
    client: &str,
) -> InternalReply {
    let headers = keep_warm_headers(
        ApiShape::ChatCompletions,
        None,
        is_copilot_profile(state, model_id),
    );
    send_internal(
        state,
        model_id,
        UpstreamPath::Strip(STAGE_CHAT_PATH),
        &headers,
        body,
        client,
        None,
    )
    .await
}

/// Sends one hub-initiated request without fallbacks and records it as a pinned request.
async fn send_internal(
    state: &AppState,
    model_id: &ModelId,
    path: UpstreamPath<'_>,
    headers: &HeaderMap,
    body: Bytes,
    client: &str,
    worker: Option<String>,
) -> InternalReply {
    let body = without_unsupported_fields(state, model_id, body);
    let repair_native = matches!(path, UpstreamPath::Strip(client_path) if client_path == STAGE_CHAT_PATH)
        && may_reply_natively(state, STAGE_CHAT_PATH, model_id);
    let method = Method::POST;
    let sender = AttemptSender {
        state,
        method: &method,
        path,
        headers,
        model_id,
        attempt_timeout: None,
        force_identity_encoding: true,
        session_token: None,
        deadline: None,
        key: None,
    };
    let started = Instant::now();
    let (status, raw, upstream_end) = match sender.send(body).await {
        Ok(response) => {
            let response = if repair_native {
                repair_native_reply(response)
            } else {
                response
            };
            let status = response.status().as_u16();
            let (raw, upstream_end) =
                read_upstream_capped(response, MAX_TRANSFORM_BUFFER_BYTES).await;
            (status, raw, upstream_end)
        }
        Err(reason) => (
            StatusCode::BAD_GATEWAY.as_u16(),
            reason.into_bytes(),
            UpstreamEnd::Error,
        ),
    };
    let ok = SUCCESS_STATUS_RANGE.contains(&status) && upstream_end == UpstreamEnd::Complete;
    let cost_usd = record_internal_call(
        state,
        model_id,
        InternalCall {
            status,
            ok,
            started,
            raw: &raw,
            client,
            worker,
            session_id: claude_code_session_id(headers),
        },
    )
    .await;
    InternalReply {
        status,
        body: raw,
        ok,
        cost_usd,
    }
}

/// The result of one call the hub made on its own behalf, as [`record_internal_call`] records it.
struct InternalCall<'a> {
    status: u16,
    ok: bool,
    started: Instant,
    raw: &'a [u8],
    client: &'a str,
    worker: Option<String>,
    session_id: Option<String>,
}

/// Records a call the hub made on its own behalf under its `client` marker, and returns its cost.
async fn record_internal_call(state: &AppState, model_id: &ModelId, call: InternalCall<'_>) -> f64 {
    let usage = scrape_usage(call.raw);
    let model_key = model_id.qualified();
    let uncached_input_tokens = split_inclusive_input(
        usage.tokens_in,
        usage.cache_read_tokens,
        usage.cache_write_tokens,
    )
    .0;
    let (data_policy, served_provider, source) = outcome_provider_fields(state, &model_id.profile);
    let outcome = RequestOutcome {
        profile: model_id.profile.clone(),
        model_key,
        status: call.status,
        ts_ms: now_ms(),
        latency_ms: crate::utils::time::elapsed_ms(call.started),
        ttft_ms: None,
        tokens_in: usage.tokens_in,
        tokens_out: usage.tokens_out,
        cache_read_tokens: usage.cache_read_tokens,
        cache_write_tokens: usage.cache_write_tokens,
        uncached_input_tokens: Some(uncached_input_tokens),
        error: (!call.ok).then(|| error_reason(call.status, call.raw)),
        client: Some(call.client.to_string()),
        session_id: call.session_id,
        worker: call.worker,
        routed_by: Some(ROUTED_BY_PINNED.to_owned()),
        attempt: None,
        role: None,
        data_policy,
        served_provider,
        traceparent: None,
        task_id: None,
        source,
    };
    let cost_usd =
        crate::services::pricing::outcome_cost_parts(&state.pricing_book(), &outcome).total();
    state.record_outcome(&outcome, None);
    state.publish_live(&outcome);
    record_request(state, &outcome, None, None).await;
    cost_usd
}

/// Sends one media fallback call to `model_id` on the profile's pooled client, records it under
/// the media fallback client, and returns the reply body of a 2xx answer.
///
/// # Errors
/// The transport error, `timeout`, or `HTTP <status>` of an answer that is not a complete 2xx.
pub(crate) async fn send_media_call(
    state: &AppState,
    model_id: &ModelId,
    path: &str,
    content_type: &str,
    body: Bytes,
    timeout: Duration,
) -> Result<Bytes, String> {
    let mut headers = HeaderMap::new();
    headers.insert(
        axum::http::header::CONTENT_TYPE,
        HeaderValue::from_str(content_type).map_err(|e| e.to_string())?,
    );
    let method = Method::POST;
    let sender = AttemptSender {
        state,
        method: &method,
        path: UpstreamPath::Strip(path),
        headers: &headers,
        model_id,
        attempt_timeout: Some(timeout),
        force_identity_encoding: true,
        session_token: None,
        deadline: None,
        key: None,
    };
    let started = Instant::now();
    let (status, raw, upstream_end, failure) = match sender.send(body).await {
        Ok(response) => {
            let status = response.status().as_u16();
            let (raw, upstream_end) =
                read_upstream_capped(response, MAX_TRANSFORM_BUFFER_BYTES).await;
            (status, raw, upstream_end, format!("HTTP {status}"))
        }
        Err(reason) => (
            StatusCode::BAD_GATEWAY.as_u16(),
            reason.clone().into_bytes(),
            UpstreamEnd::Error,
            reason,
        ),
    };
    let ok = SUCCESS_STATUS_RANGE.contains(&status) && upstream_end == UpstreamEnd::Complete;
    if path == MEDIA_CAPTION_PATH {
        learn_caption_refusal(state, model_id, status, &raw);
    }
    record_internal_call(
        state,
        model_id,
        InternalCall {
            status,
            ok,
            started,
            raw: &raw,
            client: MEDIA_FALLBACK_CLIENT,
            worker: None,
            session_id: None,
        },
    )
    .await;
    if ok {
        Ok(Bytes::from(raw))
    } else {
        Err(failure)
    }
}

/// True for a Copilot Claude model sent to `/chat/completions`. Newer ones can
/// answer there in Anthropic shape, which [`repair_native_reply`] converts.
fn may_reply_natively(state: &AppState, upstream_path: &str, sent_id: &ModelId) -> bool {
    bare_path(upstream_path) == ANTHROPIC_UPSTREAM_PATH
        && sent_id.model.starts_with(CLAUDE_MODEL_PREFIX)
        && state
            .config()
            .profile(&sent_id.profile)
            .is_some_and(|profile| profile.copilot.is_some())
}

/// Puts an Anthropic-shaped success reply into `OpenAI` chat-completion shape before
/// anything reads it. An `OpenAI` reply, an error or a compressed body is left alone.
fn repair_native_reply(response: reqwest::Response) -> reqwest::Response {
    if !is_rewritable(&response) {
        return response;
    }
    let repair = NativeReplyRepair::new(is_event_stream(&response));
    rewrite_body(response, repair)
}

/// True for a streaming request a Copilot profile sends to `/responses`.
fn streams_copilot_responses(
    state: &AppState,
    path: UpstreamPath<'_>,
    json_body: Option<&Value>,
    sent_id: &ModelId,
) -> bool {
    bare_path(path.as_str()) == RESPONSES_ENDPOINT
        && json_body
            .and_then(|body| body.get("stream"))
            .and_then(Value::as_bool)
            .unwrap_or(false)
        && state
            .config()
            .profile(&sent_id.profile)
            .is_some_and(|profile| profile.copilot.is_some())
}

/// Pins one item id per `output_index` on a Copilot `/responses` stream, on the
/// raw upstream bytes, so every later rewrite or translation sees stable ids.
fn stabilize_item_ids(response: reqwest::Response) -> reqwest::Response {
    if !is_rewritable(&response) || !is_event_stream(&response) {
        return response;
    }
    rewrite_body(response, ResponsesItemIds::new())
}

/// These Azure deployments reject function tools on chat completions unless the
/// caller explicitly disables reasoning. The hub strips `[1m]` before this check.
fn azure_tools_need_responses(sent_id: &ModelId, chat: &Value) -> bool {
    let affected = matches!(
        sent_id.model.as_str(),
        "azure/gpt-6.3-astra" | "azure/gpt-6.3-astra-2026-12-11" | "azure/gpt-6.1-sol-2026-09-29"
    );
    let function_tools = chat
        .get("tools")
        .and_then(Value::as_array)
        .is_some_and(|tools| {
            !tools.is_empty()
                && tools
                    .iter()
                    .all(|t| t.get("type").and_then(Value::as_str) == Some("function"))
        });
    let none = chat
        .get("reasoning_effort")
        .and_then(Value::as_str)
        .is_some_and(|e| e.eq_ignore_ascii_case("none"));
    sent_id.profile == "llmgw" && affected && function_tools && !none
}

/// True when the Copilot catalog lists `sent_id` on `/responses` and on neither
/// `/chat/completions` nor `/v1/messages`.
fn serves_only_responses(state: &AppState, sent_id: &ModelId) -> bool {
    let catalog = state.copilot_catalog(&sent_id.profile);
    let Some(endpoints) = catalog
        .iter()
        .find(|entry| entry.get("id").and_then(Value::as_str) == Some(sent_id.model.as_str()))
        .and_then(|entry| entry.get("supported_endpoints"))
        .and_then(Value::as_array)
    else {
        return false;
    };
    let serves = |wanted: &str| {
        endpoints.iter().any(|e| e.as_str() == Some(wanted))
            && !state.endpoint_refused(&sent_id.profile, &sent_id.model, wanted)
    };
    serves(RESPONSES_ENDPOINT) && !serves(CHAT_ENDPOINT) && !serves(MESSAGES_ENDPOINT)
}

/// Puts a successful Copilot `/responses` reply into Anthropic Messages shape. An error or
/// a compressed body is left alone, so prompt-limit learning still reads it.
async fn anthropic_from_responses(
    response: reqwest::Response,
    served_model: &str,
    names: &NameMap,
) -> reqwest::Response {
    if !is_rewritable(&response) {
        return response;
    }
    if is_event_stream(&response) {
        let translator = ResponsesStream::new(served_model.to_string(), names.clone());
        return rewrite_body(stabilize_item_ids(response), translator);
    }
    let (status, version, headers) = parts_for_rewrite(&response);
    let (raw, upstream_end) = read_upstream_capped(response, MAX_TRANSFORM_BUFFER_BYTES).await;
    if upstream_end == UpstreamEnd::Open {
        let body = anthropic::response::error_body(
            StatusCode::BAD_GATEWAY.as_u16(),
            "upstream response is too large to translate into the anthropic message shape",
        );
        return rebuilt_response(StatusCode::BAD_GATEWAY, version, headers, body);
    }
    let body = anthropic::responses_message::to_anthropic(&raw, served_model, names);
    rebuilt_response(status, version, headers, body)
}

/// Puts a successful Copilot `/responses` reply into chat-completion shape. An error or
/// a compressed body is left alone, as for [`anthropic_from_responses`].
async fn chat_from_responses(
    response: reqwest::Response,
    served_model: &str,
    names: &NameMap,
    include_usage: bool,
) -> reqwest::Response {
    if !is_rewritable(&response) {
        return response;
    }
    if is_event_stream(&response) {
        let translator = ChatStream::new(served_model.to_string(), names.clone(), include_usage);
        return rewrite_body(response, translator);
    }
    let (status, version, headers) = parts_for_rewrite(&response);
    let (raw, upstream_end) = read_upstream_capped(response, MAX_TRANSFORM_BUFFER_BYTES).await;
    if upstream_end == UpstreamEnd::Open {
        let body = responses_chat::chat_error_body(
            "upstream response is too large to translate into the chat completion shape",
        );
        return rebuilt_response(StatusCode::BAD_GATEWAY, version, headers, body);
    }
    let body = responses_chat::to_chat(&raw, served_model, names);
    rebuilt_response(status, version, headers, body)
}

/// A successful, uncompressed reply, whose bytes the hub can rewrite.
fn is_rewritable(response: &reqwest::Response) -> bool {
    response.status().is_success() && !is_compressed(response.headers())
}

/// True when the body is encoded; `reqwest` has no decoders, so the hub sees raw bytes.
fn is_compressed(headers: &reqwest::header::HeaderMap) -> bool {
    headers
        .get(reqwest::header::CONTENT_ENCODING)
        .is_some_and(|encoding| encoding != IDENTITY_ENCODING)
}

/// A chunk-by-chunk rewrite of an upstream body, run before `deliver` reads it.
trait UpstreamRewrite: Send + 'static {
    /// Feeds upstream bytes and returns what is ready to send on.
    fn push(&mut self, bytes: &[u8]) -> Vec<u8>;
    /// Returns whatever is still held at the end of the body.
    fn finish(&mut self) -> Vec<u8>;
}

impl UpstreamRewrite for NativeReplyRepair {
    fn push(&mut self, bytes: &[u8]) -> Vec<u8> {
        NativeReplyRepair::push(self, bytes)
    }

    fn finish(&mut self) -> Vec<u8> {
        NativeReplyRepair::finish(self)
    }
}

impl UpstreamRewrite for ResponsesStream {
    fn push(&mut self, bytes: &[u8]) -> Vec<u8> {
        ResponsesStream::push(self, bytes)
    }

    fn finish(&mut self) -> Vec<u8> {
        ResponsesStream::finish(self)
    }
}

impl UpstreamRewrite for ResponsesItemIds {
    fn push(&mut self, bytes: &[u8]) -> Vec<u8> {
        ResponsesItemIds::push(self, bytes)
    }

    fn finish(&mut self) -> Vec<u8> {
        ResponsesItemIds::finish(self)
    }
}

impl UpstreamRewrite for ChatStream {
    fn push(&mut self, bytes: &[u8]) -> Vec<u8> {
        ChatStream::push(self, bytes)
    }

    fn finish(&mut self) -> Vec<u8> {
        ChatStream::finish(self)
    }
}

/// Rebuilds `response` with its body streamed through `rewrite`; status,
/// version and headers carry over, except the now-wrong `content-length`.
fn rewrite_body(response: reqwest::Response, rewrite: impl UpstreamRewrite) -> reqwest::Response {
    let (status, version, headers) = parts_for_rewrite(&response);
    let rewritten = futures_util::stream::unfold(
        Some((response.bytes_stream(), rewrite)),
        |step| async move {
            let (mut inner, mut rewrite) = step?;
            loop {
                match inner.next().await {
                    Some(Ok(bytes)) => {
                        let out = rewrite.push(&bytes);
                        if !out.is_empty() {
                            return Some((Ok(Bytes::from(out)), Some((inner, rewrite))));
                        }
                    }
                    Some(Err(e)) => return Some((Err(e), None)),
                    None => {
                        let tail = rewrite.finish();
                        return (!tail.is_empty()).then(|| (Ok(Bytes::from(tail)), None));
                    }
                }
            }
        },
    );
    rebuilt_response(
        status,
        version,
        headers,
        reqwest::Body::wrap_stream(rewritten),
    )
}

/// The status, version and headers a rewritten body keeps; `content-length` no longer holds.
fn parts_for_rewrite(response: &reqwest::Response) -> (StatusCode, reqwest::Version, HeaderMap) {
    let mut headers = response.headers().clone();
    headers.remove(reqwest::header::CONTENT_LENGTH);
    (response.status(), response.version(), headers)
}

/// True when the upstream serves Anthropic token counting for this model.
fn serves_native_count_tokens(state: &AppState, model_id: &ModelId) -> bool {
    state
        .upstream_model(&model_id.profile, &model_id.model)
        .is_some_and(|model| model.native_messages)
}

/// Answers `count_tokens` locally, with the byte-based estimate, for an
/// upstream without the route. It saves the round trip and the 405 it returns.
fn local_count_tokens(body_bytes: usize) -> Response {
    let body = serde_json::json!({"input_tokens": estimated_text_tokens(body_bytes)});
    let mut response = Response::new(Body::from(body.to_string()));
    response.headers_mut().insert(
        axum::http::header::CONTENT_TYPE,
        HeaderValue::from_static("application/json"),
    );
    response
}

/// Copilot serves Anthropic token counting at `/v1/messages/count_tokens`, so a
/// native Claude model keeps the `/v1` that `Strip` would drop.
fn native_count_tokens_path(
    client_path: &str,
    catalog: Option<&UpstreamModel>,
) -> Option<UpstreamPath<'static>> {
    let is_count_tokens = bare_path(client_path) == NATIVE_COUNT_TOKENS_PATH;
    (is_count_tokens && catalog.is_some_and(|model| model.native_messages))
        .then_some(UpstreamPath::Verbatim(NATIVE_COUNT_TOKENS_PATH))
}

/// The path an attempt is sent to, appended to the profile's base URL.
#[derive(Clone, Copy)]
enum UpstreamPath<'a> {
    /// A client-facing `/v1/...` path; upstream bases already end at the API
    /// root, so the `/v1` is dropped.
    Strip(&'a str),
    /// An upstream path that keeps its `/v1`, such as Copilot's `/v1/messages`, or one
    /// already stripped, such as a keep-warm ping's stored path.
    Verbatim(&'a str),
}

impl<'a> UpstreamPath<'a> {
    fn as_str(self) -> &'a str {
        match self {
            UpstreamPath::Strip(path) => path.strip_prefix("/v1").unwrap_or(path),
            UpstreamPath::Verbatim(path) => path,
        }
    }
}

/// The `/v1/messages` route strips the caller's `anthropic-version`, but the Anthropic API
/// requires one, so a native attempt sends the default.
fn with_anthropic_version(headers: &HeaderMap) -> HeaderMap {
    let mut native = headers.clone();
    if !native.contains_key(HEADER_ANTHROPIC_VERSION) {
        native.insert(
            HEADER_ANTHROPIC_VERSION,
            HeaderValue::from_static(DEFAULT_ANTHROPIC_VERSION),
        );
    }
    native
}

/// One upstream call of `AttemptSender::send`, kept whole so a Copilot 401 can be
/// re-sent with fresh credentials.
struct UpstreamRequest<'a> {
    state: &'a AppState,
    client: &'a reqwest::Client,
    profile: &'a ProfileConfig,
    /// The API root of a leased local model, used instead of the profile's base URL.
    api_base: Option<&'a str>,
    method: &'a Method,
    upstream_path: &'a str,
    headers: &'a HeaderMap,
    force_identity_encoding: bool,
    timeout: Option<Duration>,
    /// Copilot Auto's `Copilot-Session-Token`, on `<profile>/auto` requests only.
    session_token: Option<&'a str>,
    /// The key to send with, in place of the pool's pick.
    key: Option<usize>,
}

/// The URL an attempt is sent to. A peer hub serves client-facing `/v1/...`
/// paths, so a stripped path regains `/v1` unless its base already ends there.
fn upstream_url(base: &str, path: &str, profile: &ProfileConfig) -> String {
    let base_root = base.trim_end_matches('/');
    let needs_v1 =
        profile.peer.is_some() && !path.starts_with("/v1") && !base_root.ends_with("/v1");
    if needs_v1 {
        format!("{base_root}/v1{path}")
    } else {
        format!("{base}{path}")
    }
}

fn prepare_peer_headers(headers: &mut HeaderMap, profile: &ProfileConfig) -> Result<(), String> {
    if profile.peer.is_none() {
        return Err(format!("profile {} is not a peer", profile.name));
    }
    let identity = crate::configs::PeerConfig::identity_url(&profile.base_url);
    let via = headers
        .get(crate::services::peer::VIA_HEADER)
        .and_then(|value| value.to_str().ok())
        .unwrap_or_default()
        .split(',')
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_owned)
        .collect::<Vec<_>>();
    if via.iter().any(|value| value == &identity) {
        return Err(format!("peer loop detected for {}", profile.name));
    }
    let hops = headers
        .get(crate::services::peer::HOP_HEADER)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.parse::<usize>().ok())
        .unwrap_or(0);
    if hops >= crate::services::peer::MAX_HOPS {
        return Err("peer hop limit exceeded (maximum 2)".to_string());
    }
    headers.insert(
        crate::services::peer::HOP_HEADER,
        HeaderValue::from_str(&(hops + 1).to_string()).map_err(|e| e.to_string())?,
    );
    let mut identities = via;
    identities.push(identity);
    headers.insert(
        crate::services::peer::VIA_HEADER,
        HeaderValue::from_str(&identities.join(",")).map_err(|e| e.to_string())?,
    );
    Ok(())
}

impl UpstreamRequest<'_> {
    /// Returns the response and the Copilot bearer it was sent with. The
    /// timeout covers the credential lookup as well as the upstream call.
    async fn send(&self, body: Bytes) -> Result<(reqwest::Response, Option<String>), String> {
        let send = self.resolve_and_send(body);
        let result = match self.timeout {
            Some(timeout) => tokio::time::timeout(timeout, send)
                .await
                .map_err(|_| "timeout".to_string())?,
            None => send.await,
        };
        self.state.managed().touch(&self.profile.name);
        result
    }

    async fn resolve_and_send(
        &self,
        body: Bytes,
    ) -> Result<(reqwest::Response, Option<String>), String> {
        let mut forwarded = filter_request_headers(self.headers);
        self.state
            .drop_unsupported_betas(&self.profile.name, &mut forwarded);
        if self.profile.peer.is_some() {
            prepare_peer_headers(&mut forwarded, self.profile)?;
        }
        if self.force_identity_encoding {
            forwarded.insert("accept-encoding", HeaderValue::from_static("identity"));
        }
        if let Some(token) = self.session_token {
            let mut value = HeaderValue::from_str(token).map_err(|_| {
                "the Copilot Auto session token is not a valid header value".to_string()
            })?;
            value.set_sensitive(true);
            forwarded.insert(HEADER_COPILOT_SESSION_TOKEN, value);
        }
        let (base, copilot_bearer) = upstream_auth::resolve_with_key(
            self.state,
            self.client,
            self.profile,
            self.upstream_path,
            &body,
            &mut forwarded,
            self.key,
        )
        .await?;
        let base = self.api_base.unwrap_or(&base);
        let url = upstream_url(base, self.upstream_path, self.profile);
        let headers = to_reqwest_headers(&forwarded);
        let build = |body: Bytes| {
            let mut request = self
                .client
                .request(self.method.clone(), &url)
                .headers(headers.clone());
            for (name, value) in &self.profile.extra_headers {
                request = request.header(name, value);
            }
            if !body.is_empty() {
                request = request.body(body);
            }
            request
        };
        let response = match build(body.clone()).send().await {
            Ok(response) => response,
            Err(first) if send_error::is_retryable(&first) => {
                tracing::warn!(
                    profile = %self.profile.name,
                    error = %send_error::describe(&first),
                    "upstream send failed before the request reached the server, sending it again"
                );
                tokio::time::sleep(SEND_RETRY_DELAY).await;
                build(body)
                    .send()
                    .await
                    .map_err(|e| format!("connect error: {}", send_error::describe(&e)))?
            }
            Err(e) => return Err(format!("connect error: {}", send_error::describe(&e))),
        };
        Ok((response, copilot_bearer))
    }
}

/// The event a dispatch to `model_id` starts from: the route's template with this attempt's key and effort.
fn selected_event(
    state: &AppState,
    template: &SelectionEvent,
    model_id: &ModelId,
    effort: Option<EffortLevel>,
) -> SelectionEvent {
    SelectionEvent {
        attempt: Some(state.selection_log().attempt_key()),
        model: model_id.qualified(),
        selected_effort: effort,
        sent_effort: effort,
        ..template.clone()
    }
}

/// Records `event` moved to `next`, with the upstream `status` when there is one, and returns the recorded event.
fn record_transition(
    state: &AppState,
    event: &SelectionEvent,
    next: SelectionState,
    status: Option<u16>,
) -> SelectionEvent {
    let moved = SelectionEvent {
        status,
        ..event.in_state(next)
    };
    state.selection_log().record(moved.clone());
    moved
}

/// The attempt key and `snake_case` work role of a dispatch's selection, which a request row carries to join its events.
fn outcome_attempt(selection: Option<&SelectionEvent>) -> (Option<String>, Option<String>) {
    let attempt = selection.and_then(|event| event.attempt.clone());
    let role = selection
        .and_then(|event| event.role)
        .map(|role| role.as_str().to_owned());
    (attempt, role)
}

/// Records how a delivered attempt ended: completed once the upstream body ended, cancelled when the stream stopped first.
fn finish_selection(
    state: &AppState,
    selection: Option<SelectionEvent>,
    outcome: &RequestOutcome,
    stop: Option<StopCause>,
) {
    let Some(event) = selection else {
        return;
    };
    let next = if stop.is_none() {
        SelectionState::Completed
    } else {
        SelectionState::Cancelled
    };
    if let Some((worker, attempt)) = completed_solver_attempt(&event, next) {
        state.attempt_tracker().note_completed(worker, attempt);
    }
    state.selection_log().record(SelectionEvent {
        status: Some(outcome.status),
        latency_ms: Some(outcome.latency_ms),
        tokens_in: reported(outcome.tokens_in),
        tokens_out: reported(outcome.tokens_out),
        cache_read_tokens: reported(outcome.cache_read_tokens),
        cache_write_tokens: reported(outcome.cache_write_tokens),
        ..event.in_state(next)
    });
}

/// The worker and attempt of a solver event that ends in `next` as Completed, the pair the outcome tracker keys on.
fn completed_solver_attempt(event: &SelectionEvent, next: SelectionState) -> Option<(&str, &str)> {
    if next != SelectionState::Completed || event.stage != SelectionStage::Solver {
        return None;
    }
    Some((event.worker.as_deref()?, event.attempt.as_deref()?))
}

/// Why a delivered answer ended before its upstream body did.
#[derive(Clone, Copy)]
enum StopCause {
    /// The response body was dropped first: the client closed it.
    ClientDisconnect,
    /// The upstream read failed after the answer started.
    ProviderError,
    /// An operator cutoff ended the answer: the hub closed it, not the client.
    OperatorCutoff,
    /// The hub ended the answer, for the reason it names.
    HubReject(&'static str),
}

/// The stop cause of a stream by how its upstream body ended; `None` when it completed.
fn stop_cause_of(end: UpstreamEnd) -> Option<StopCause> {
    match end {
        UpstreamEnd::Complete => None,
        UpstreamEnd::Error => Some(StopCause::ProviderError),
        UpstreamEnd::Open => Some(StopCause::ClientDisconnect),
        UpstreamEnd::Cutoff => Some(StopCause::OperatorCutoff),
    }
}

/// The client's path and the upstream's, as a request's log lines name them.
#[derive(Clone, Copy)]
struct LogPaths<'a> {
    client: &'a str,
    upstream: &'a str,
}

/// Logs an answer that ended early, with its cause, both paths, and how much reached the client.
fn log_cancel(
    outcome: &RequestOutcome,
    stop: Option<StopCause>,
    paths: LogPaths<'_>,
    bytes_sent: u64,
    upstream_end: UpstreamEnd,
) {
    let Some(cause) = stop else {
        return;
    };
    let (kind, reason) = match cause {
        StopCause::ClientDisconnect => ("client_disconnect", "the client closed the response"),
        StopCause::ProviderError => ("provider_error", "the upstream read failed"),
        StopCause::OperatorCutoff => ("operator_cutoff", "an operator cutoff closed the response"),
        StopCause::HubReject(reason) => ("hub_reject", reason),
    };
    tracing::info!(
        model = %outcome.model_key,
        client_path = paths.client,
        upstream_path = paths.upstream,
        latency_ms = outcome.latency_ms,
        bytes_sent,
        upstream_end = upstream_end.as_str(),
        cause = kind,
        "request cancelled: {reason}"
    );
}

/// A count the upstream reported, or `None` when it reported none.
fn reported(count: u64) -> Option<u64> {
    (count > 0).then_some(count)
}

/// Saves the request body of one dispatch as its prompt text. The write runs on a spawned task, off the request path.
fn save_prompt(state: &AppState, selection: &SelectionEvent, body: &Bytes) {
    let Some(attempt) = selection.attempt.clone() else {
        return;
    };
    let prompt = body.slice(..body.len().min(CAPTURE_TEXT_BYTES));
    let state = state.clone();
    tokio::spawn(async move {
        let text = String::from_utf8_lossy(&prompt);
        save_text(&state, |store| {
            store.save_selection_prompt(&attempt, now_ms(), &text)
        });
    });
}

/// Saves the answer of one dispatch from its raw upstream reply, read with `answer_text`. Callers on the request path spawn it.
/// The outcome a finished review gives the solver attempt. A review that failed to run judged nothing.
fn review_outcome_code(rejected: bool, review_failed: bool) -> Option<OutcomeCode> {
    if rejected {
        Some(OutcomeCode::ReviewRejected)
    } else if review_failed {
        None
    } else {
        Some(OutcomeCode::ReviewPassed)
    }
}

/// Classifies `tool_text` as test output and saves the result for `attempt`, off the request path.
fn classify_outcome_later(state: &AppState, attempt: String, worker: String, tool_text: String) {
    let state = state.clone();
    let parent = apm::current();
    tokio::task::spawn_blocking(move || {
        let Some(code) = classify_test_output(&tool_text) else {
            return;
        };
        let outcome = AttemptOutcome {
            code,
            source: OutcomeSource::Heuristic,
        };
        write_outcome(&state, &attempt, Some(&worker), &outcome, parent);
    });
}

/// Saves `outcome` for `attempt` on a blocking thread, so the store lock never holds up a response.
fn save_outcome_later(
    state: &AppState,
    attempt: String,
    worker: Option<String>,
    outcome: AttemptOutcome,
) {
    let state = state.clone();
    let parent = apm::current();
    tokio::task::spawn_blocking(move || {
        write_outcome(&state, &attempt, worker.as_deref(), &outcome, parent);
    });
}

/// Writes one outcome row. `parent` is the span of the request that caused it, when export is on.
pub(crate) fn write_outcome(
    state: &AppState,
    attempt: &str,
    worker: Option<&str>,
    outcome: &AttemptOutcome,
    parent: Option<apm::SpanCtx>,
) {
    let started = Instant::now();
    let result = state
        .store()
        .map(|store| store.save_attempt_outcome(attempt, worker, outcome, now_ms()));
    if let Some(Err(e)) = &result {
        tracing::warn!("attempt outcome write failed: {e}");
    }
    if let (Some(parent), Some(result)) = (parent, result) {
        let outcome = if result.is_ok() {
            apm::Outcome::Ok
        } else {
            apm::Outcome::Error
        };
        apm::finish(parent.child(), apm::OP_OUTCOME, outcome, "unknown", started);
    }
}

fn save_answer(state: &AppState, attempt: &str, raw: &[u8]) {
    let text = crate::services::answer_text::answer_text(raw);
    save_text(state, |store| {
        store.save_selection_answer(attempt, now_ms(), &text)
    });
}

/// Runs one text write against the store. A store without text support, or a failed write, is logged and skipped.
fn save_text(
    state: &AppState,
    write: impl FnOnce(&crate::services::store::Store) -> Result<(), String>,
) {
    let Some(store) = state.store() else {
        return;
    };
    if let Err(e) = write(store) {
        tracing::debug!("selection text is not saved: {e}");
    }
}

/// The stream-end observer finishes the route span once it has the failure reason.
#[derive(Clone, Copy)]
struct DeferredRouteSpan;

/// Streams the upstream response through, scraping usage from a rolling tail and recording stats at stream end.
/// `transform` rewrites frames when `Some`; `None` passes bytes through untouched, and `finish()` output ends the body.
// Each input is a separate per-response value, so bundling them would only rename them.
#[allow(
    clippy::too_many_arguments,
    clippy::too_many_lines,
    reason = "The stream-end task records one answer in order; a split would thread the same state through helpers"
)]
fn build_response(
    state: &AppState,
    upstream: reqwest::Response,
    client_path: &str,
    upstream_path: &str,
    model_id: &ModelId,
    attempts_trail: &[String],
    started: Instant,
    transform: Option<BodyTransform>,
    client: Option<String>,
    worker: Option<String>,
    session_id: Option<String>,
    commit: Option<SmartAutoCommit>,
    selection: Option<SelectionEvent>,
    prompt_body: Option<Bytes>,
    routed_by: String,
    keep_warm: Option<KeepWarmLease>,
    request_state: Option<Arc<Extensions>>,
    metadata: RequestMetadata,
) -> Response {
    let status = upstream.status();
    let reset = reset_hint(&upstream);
    let limit_model =
        prompt_limit_model(state, status, upstream.headers(), model_id, upstream_path);
    let rejected_model =
        rejected_limit_model(state, status, upstream.headers(), model_id, upstream_path);
    // Read before `bytes_stream()` consumes the response. A comment frame
    // injected into a JSON body would corrupt it, so this is SSE-only.
    let is_stream = is_event_stream(&upstream);
    let keepalive = is_stream.then(|| state.config().sse_keepalive).flatten();
    let mut response_headers = filter_response_headers(&headermap_from_reqwest(upstream.headers()));
    if transform.is_some() {
        // The rewritten body has no encoding. The attempt asked for `identity`,
        // but the header is stripped rather than trusting the upstream to honour it.
        response_headers.remove("content-encoding");
    }
    insert_header(
        &mut response_headers,
        HEADER_SERVED_MODEL,
        &model_id.qualified(),
    );
    insert_header(
        &mut response_headers,
        HEADER_ATTEMPTS,
        &attempts_trail.join(", "),
    );

    let state_for_stats = state.clone();
    let client_path = client_path.to_owned();
    let path = upstream_path.to_owned();
    let learn_model = model_id.clone();
    let (attempt, role) = outcome_attempt(selection.as_ref());
    let (data_policy, served_provider, source) = outcome_provider_fields(state, &model_id.profile);
    let outcome_seed = RequestOutcome {
        profile: model_id.profile.clone(),
        model_key: model_id.qualified(),
        status: status.as_u16(),
        ts_ms: 0,
        latency_ms: 0,
        ttft_ms: None,
        tokens_in: 0,
        tokens_out: 0,
        cache_read_tokens: 0,
        cache_write_tokens: 0,
        uncached_input_tokens: None,
        error: None,
        client,
        session_id,
        worker,
        routed_by: Some(routed_by),
        attempt,
        role,
        data_policy,
        served_provider,
        traceparent: metadata.traceparent,
        task_id: metadata.task_id,
        source,
    };

    let (summary_sender, summary_receiver) = tokio::sync::oneshot::channel::<StreamSummary>();
    let capture_answer = selection.as_ref().and_then(|event| event.attempt.clone());
    let watchdog = state
        .config()
        .profile(&model_id.profile)
        .is_some_and(|profile| profile.local.is_some())
        .then(|| {
            let prompt_tokens = prompt_body
                .as_ref()
                .map_or(0, |body| estimated_text_tokens(body.len()));
            let first_byte = (prompt_tokens > 0)
                .then(|| {
                    state
                        .local_tuner()
                        .prefill_budget(&model_id.qualified(), prompt_tokens)
                })
                .flatten()
                .map(|estimate_ms| {
                    timeout_budget_ms(
                        estimate_ms,
                        state
                            .config()
                            .profile(&model_id.profile)
                            .and_then(|profile| profile.tuner.prefill_guard),
                    )
                })
                .map(Duration::from_millis);
            StreamWatchdog::new(
                first_byte,
                state
                    .config()
                    .profile(&model_id.profile)
                    .and_then(|profile| profile.local.as_ref())
                    .map_or(Duration::from_mins(1), |local| local.stream_idle_timeout),
            )
        });

    let observed = futures_util::stream::unfold(
        StreamState {
            inner: upstream.bytes_stream(),
            head: Vec::new(),
            tail: Vec::new(),
            transform,
            sender: Some(summary_sender),
            ended: false,
            started,
            ttft_ms: None,
            keepalive,
            watchdog,
            last_upstream: Instant::now(),
            watchdog_model: state
                .config()
                .profile(&model_id.profile)
                .is_some_and(|profile| profile.local.is_some())
                .then(|| {
                    (
                        model_id.profile.clone(),
                        model_id.model.clone(),
                        Arc::clone(state.local_pool()),
                    )
                }),
            upstream_end: UpstreamEnd::Open,
            bytes_sent: 0,
            trailing_newlines: 2,
            answer: capture_answer.as_ref().map(|_| Vec::new()),
            cutoffs: Arc::clone(state.cutoffs()),
            cutoff_scope: model_id.profile.clone(),
            is_sse: is_stream,
        },
        pump,
    );

    let route_span = apm::current();
    let defer_route = route_span.is_some() && status.as_u16() >= ERROR_STATUS_MIN;
    let provider_model = model_id.qualified();
    tokio::spawn(async move {
        let mut summary = summary_receiver.await.unwrap_or_default();
        let error = (outcome_seed.status >= ERROR_STATUS_MIN)
            .then(|| error_reason(outcome_seed.status, &summary.tail));
        if let Some(route) = route_span {
            let outcome = match summary.upstream_end {
                UpstreamEnd::Error => apm::Outcome::Error,
                UpstreamEnd::Cutoff | UpstreamEnd::Open => apm::Outcome::Cancelled,
                UpstreamEnd::Complete => {
                    apm::Outcome::from_response(outcome_seed.status, error.as_deref())
                }
            };
            apm::finish(
                route.child(),
                apm::OP_PROVIDER,
                outcome,
                &provider_model,
                started,
            );
            if defer_route {
                apm::finish(route, apm::OP_ROUTE, outcome, "unknown", started);
            }
        }
        if let Some(model) = &limit_model {
            state_for_stats.learn_prompt_limit(&outcome_seed.profile, model, &summary.tail);
        }
        if let Some(model) = &rejected_model {
            state_for_stats.learn_rejected_prompt_limit(
                &outcome_seed.profile,
                model,
                &summary.tail,
            );
        }
        learn_image_refusal(
            &state_for_stats,
            &learn_model,
            outcome_seed.status,
            &summary.tail,
        );
        let usage = summary_usage(&summary);
        observe_accepted_prompt(
            &state_for_stats,
            &learn_model,
            outcome_seed.status,
            &path,
            &usage,
        );
        let uncached_input_tokens = (!path.ends_with(MESSAGES_ENDPOINT)).then(|| {
            split_inclusive_input(
                usage.tokens_in,
                usage.cache_read_tokens,
                usage.cache_write_tokens,
            )
            .0
        });
        let answer = std::mem::take(&mut summary.answer);
        if let Some(ttft_ms) = summary
            .ttft_ms
            .filter(|_| is_stream && outcome_seed.status < ERROR_STATUS_MIN)
        {
            state_for_stats.model_health().record_ttft(
                &learn_model.qualified(),
                &client_path,
                ttft_ms,
                Instant::now(),
            );
        }
        let outcome = RequestOutcome {
            latency_ms: crate::utils::time::elapsed_ms(started),
            ttft_ms: summary.ttft_ms,
            tokens_in: usage.tokens_in,
            tokens_out: usage.tokens_out,
            cache_read_tokens: usage.cache_read_tokens,
            cache_write_tokens: usage.cache_write_tokens,
            uncached_input_tokens,
            error,
            ..outcome_seed
        };
        let logs = LogPaths {
            client: &client_path,
            upstream: &path,
        };
        log_failure(&outcome, logs, summary.bytes_sent, summary.upstream_end);
        if let Some(mut commit) = commit
            .filter(|_| summary.upstream_end == UpstreamEnd::Complete && outcome.error.is_none())
        {
            commit.prefix_tokens = outcome.cache_read_tokens + outcome.cache_write_tokens;
            commit.apply(&state_for_stats);
        }
        if let Some(mut lease) = keep_warm {
            let complete = summary.upstream_end == UpstreamEnd::Complete && outcome.error.is_none();
            if complete {
                let pays = KeepWarm::pays_off(
                    state_for_stats.pricing_book().rates_for(&outcome.model_key),
                    state_for_stats.config().keep_warm.idle_cap,
                );
                let cached = outcome.cache_read_tokens + outcome.cache_write_tokens;
                if pays {
                    let card = state_for_stats
                        .pricing_book()
                        .price_card_for(&outcome.model_key);
                    lease.complete(KeepWarm::cached_prompt(&outcome, card));
                } else {
                    lease.complete_unpaid(cached);
                }
            } else {
                lease.not_kept(SkipReason::NotKeptIncompleteStream);
            }
        }
        if let Some(attempt) = capture_answer {
            save_answer(&state_for_stats, &attempt, &answer);
        }
        note_terminal_health(
            &state_for_stats,
            &learn_model,
            &client_path,
            outcome_seed.status,
            summary.upstream_end,
        );
        let stop = stop_cause_of(summary.upstream_end);
        log_cancel(
            &outcome,
            stop,
            logs,
            summary.bytes_sent,
            summary.upstream_end,
        );
        finish_selection(&state_for_stats, selection, &outcome, stop);
        state_for_stats.record_outcome(&outcome, request_state.as_ref());
        let reset_ms = warning_reset(&outcome, reset, &summary.tail);
        state_for_stats
            .live_feed()
            .publish_with_reset(&outcome, reset_ms, || state_for_stats.pricing_book());
        record_request(
            &state_for_stats,
            &outcome,
            prompt_body.map(|b| (b, logs)),
            reset_ms,
        )
        .await;
    });

    let mut builder = Response::builder().status(status);
    if defer_route {
        builder = builder.extension(DeferredRouteSpan);
    }
    if let Some(headers_mut) = builder.headers_mut() {
        *headers_mut = response_headers;
    }
    builder
        .body(Body::from_stream(observed))
        .unwrap_or_else(|_| {
            let mut fallback = Response::new(Body::empty());
            *fallback.status_mut() = StatusCode::INTERNAL_SERVER_ERROR;
            fallback
        })
}

async fn pump<S>(state: StreamState<S>) -> Option<(Result<Bytes, reqwest::Error>, StreamState<S>)>
where
    S: futures_util::Stream<Item = reqwest::Result<Bytes>> + Unpin,
{
    let (item, mut state) = pump_step(state).await?;
    if let Ok(bytes) = &item {
        state.bytes_sent += bytes.len() as u64;
        state.trailing_newlines = trailing_newlines(state.trailing_newlines, bytes);
    }
    Some((item, state))
}

/// The newline count at the end of a stream after `bytes` follows a stream that ended with
/// `before` newlines. Carriage returns do not reset the count, so `\r\n\r\n` counts as two.
fn trailing_newlines(before: u8, bytes: &[u8]) -> u8 {
    let mut count = 0u8;
    for &byte in bytes.iter().rev() {
        match byte {
            b'\n' => count = count.saturating_add(1),
            b'\r' => {}
            _ => return count,
        }
    }
    before.saturating_add(count)
}

/// One step of the response body stream: forward or rewrite the next upstream
/// chunk, and on end-of-upstream emit the transform's tail and hand the stats
/// task its summary.
async fn pump_step<S>(
    mut state: StreamState<S>,
) -> Option<(Result<Bytes, reqwest::Error>, StreamState<S>)>
where
    S: futures_util::Stream<Item = reqwest::Result<Bytes>> + Unpin,
{
    loop {
        if !state.ended {
            let watchdog_timeout = state
                .watchdog
                .as_ref()
                .and_then(StreamWatchdog::active_timeout)
                .map(|timeout| timeout.saturating_sub(state.last_upstream.elapsed()));
            let next = next_chunk(&mut state.inner, state.keepalive, watchdog_timeout);
            let cutoff = state.cutoffs.wait_for_active(&state.cutoff_scope);
            let chunk = tokio::select! {
                chunk = next => chunk,
                () = cutoff => {
                    if let Some(event) = finish_cutoff(&mut state) {
                        return Some((Ok(event), state));
                    }
                    continue;
                }
            };
            match chunk {
                // Nothing from upstream for a whole interval. The frame goes
                // out ahead of the transform and without touching `tail` or
                // `ttft_ms`: it is the hub's own byte, not the upstream's, and
                // must not show up in usage scraping or latency stats.
                NextChunk::Stall => {
                    tracing::warn!("local model stream stalled");
                    state.upstream_end = UpstreamEnd::Error;
                    state.ended = true;
                    if let Some((profile, model, pool)) = state.watchdog_model.take() {
                        tokio::spawn(async move {
                            pool.restart(&profile, &model).await;
                        });
                    }
                    let event = stall_event("local model stream stalled");
                    return Some((Ok(event), state));
                }
                // A comment inside an open event corrupts it, so the ping waits for the event to end.
                NextChunk::Idle if state.trailing_newlines < 2 => continue,
                NextChunk::Idle => {
                    let ping = Bytes::from_static(SSE_KEEPALIVE_FRAME.as_bytes());
                    return Some((Ok(ping), state));
                }
                NextChunk::Chunk(Ok(bytes)) => {
                    if let Some(output) = push_chunk(&mut state, bytes) {
                        return Some((Ok(output), state));
                    }
                    continue;
                }
                // A mid-stream read error is unrecoverable either way; with a
                // transform active the client is still owed a well-formed tail,
                // so the error ends the stream instead of being forwarded.
                NextChunk::Chunk(Err(e)) if state.transform.is_none() => {
                    state.upstream_end = UpstreamEnd::Error;
                    return Some((Err(e), state));
                }
                NextChunk::Chunk(Err(e)) => {
                    tracing::warn!("upstream stream error, closing translated stream: {e}");
                    state.upstream_end = UpstreamEnd::Error;
                    state.ended = true;
                    if state.transform.as_mut().is_some_and(BodyTransform::abort) {
                        // Close a half-sent event first, so the error event parses on its own.
                        let close = if state.trailing_newlines < 2 {
                            "\n\n"
                        } else {
                            ""
                        };
                        let event = stall_event(&format!("upstream stream error: {e}"));
                        let mut out = Vec::with_capacity(close.len() + event.len());
                        out.extend_from_slice(close.as_bytes());
                        out.extend_from_slice(&event);
                        return Some((Ok(Bytes::from(out)), state));
                    }
                }
                NextChunk::End => {
                    state.upstream_end = UpstreamEnd::Complete;
                    state.ended = true;
                }
            }
        }

        let tail_chunk = state.transform.as_mut().map(BodyTransform::finish);
        finish_stream_summary(
            &mut state,
            tail_chunk.as_ref().map_or(0, |bytes| bytes.len() as u64),
        );
        return match tail_chunk {
            Some(bytes) if !bytes.is_empty() => Some((Ok(Bytes::from(bytes)), state)),
            _ => None,
        };
    }
}

/// What one poll of the upstream body produced.
enum NextChunk {
    Stall,
    /// The keepalive interval elapsed with the upstream still silent.
    Idle,
    Chunk(reqwest::Result<Bytes>),
    End,
}

/// Awaits the next upstream chunk, giving up after `keepalive` so the caller
/// can send a comment frame and come back.
///
/// Cancelling the `next()` future on timeout loses nothing: `Stream::poll_next`
/// only yields an item by returning `Ready`, so a future dropped while `Pending`
/// has consumed nothing. Without `keepalive` this is a plain `next().await`.
async fn next_chunk<S>(
    inner: &mut S,
    keepalive: Option<Duration>,
    watchdog_timeout: Option<Duration>,
) -> NextChunk
where
    S: futures_util::Stream<Item = reqwest::Result<Bytes>> + Unpin,
{
    let interval = watchdog_timeout
        .zip(keepalive)
        .map_or(watchdog_timeout, |(watchdog, keepalive)| {
            Some(watchdog.min(keepalive))
        });
    let Some(interval) = interval.or(keepalive) else {
        return match inner.next().await {
            Some(item) => NextChunk::Chunk(item),
            None => NextChunk::End,
        };
    };
    match tokio::time::timeout(interval, inner.next()).await {
        Err(_)
            if watchdog_timeout
                .is_some_and(|watchdog| watchdog <= keepalive.unwrap_or(watchdog)) =>
        {
            NextChunk::Stall
        }
        Err(_) => NextChunk::Idle,
        Ok(Some(item)) => NextChunk::Chunk(item),
        Ok(None) => NextChunk::End,
    }
}

/// The per-response state the body stream carries while it drains.
struct StreamState<S> {
    inner: S,
    head: Vec<u8>,
    tail: Vec<u8>,
    transform: Option<BodyTransform>,
    sender: Option<tokio::sync::oneshot::Sender<StreamSummary>>,
    ended: bool,
    started: Instant,
    ttft_ms: Option<u64>,
    watchdog: Option<StreamWatchdog>,
    /// When the upstream last sent bytes, or when the stream began. The watchdog counts from here.
    last_upstream: Instant,
    watchdog_model: Option<(String, String, Arc<LocalPool>)>,
    /// Idle gap after which a keepalive comment goes out. `None` on every
    /// non-SSE body and whenever the knob is off — see `pump`.
    keepalive: Option<Duration>,
    /// How the upstream body ended; `Open` until it does.
    upstream_end: UpstreamEnd,
    /// Bytes handed to the client so far, keepalive comments included.
    bytes_sent: u64,
    /// Newlines at the end of the bytes sent so far, `\r` ignored. Below 2 means an SSE event is
    /// still open, so a keepalive comment would land inside it.
    trailing_newlines: u8,
    /// The upstream bytes kept for the answer text, up to `CAPTURE_TEXT_BYTES`. `None` when the attempt is not in Smart Auto history.
    answer: Option<Vec<u8>>,
    cutoffs: Arc<crate::services::cutoffs::Cutoffs>,
    cutoff_scope: String,
    is_sse: bool,
}

fn cutoff_event(message: &str) -> Bytes {
    stall_event(message)
}

fn push_chunk<S>(state: &mut StreamState<S>, bytes: Bytes) -> Option<Bytes> {
    state.last_upstream = Instant::now();
    if let Some(watchdog) = state.watchdog.as_mut() {
        watchdog.received_bytes();
    }
    if state.ttft_ms.is_none() {
        state.ttft_ms = Some(crate::utils::time::elapsed_ms(state.started));
    }
    append_head(&mut state.head, &bytes);
    append_tail(&mut state.tail, &bytes);
    if let Some(answer) = state.answer.as_mut() {
        let room = CAPTURE_TEXT_BYTES.saturating_sub(answer.len());
        answer.extend_from_slice(&bytes[..room.min(bytes.len())]);
    }
    let Some(active) = state.transform.as_mut() else {
        return Some(bytes);
    };
    let out = active.push(&bytes);
    (!out.is_empty()).then(|| Bytes::from(out))
}

fn finish_stream_summary<S>(state: &mut StreamState<S>, tail_bytes: u64) {
    if let Some(sender) = state.sender.take() {
        let _ = sender.send(StreamSummary {
            head: std::mem::take(&mut state.head),
            tail: std::mem::take(&mut state.tail),
            observed_usage: state
                .transform
                .as_ref()
                .and_then(BodyTransform::observed_usage),
            ttft_ms: state.ttft_ms,
            upstream_end: state.upstream_end,
            bytes_sent: state.bytes_sent + tail_bytes,
            answer: state.answer.take().unwrap_or_default(),
        });
    }
    state.transform = None;
}

fn finish_cutoff<S>(state: &mut StreamState<S>) -> Option<Bytes>
where
    S: futures_util::Stream<Item = reqwest::Result<Bytes>> + Unpin,
{
    state.upstream_end = UpstreamEnd::Cutoff;
    state.ended = true;
    if !state.is_sse {
        return None;
    }
    let close = if state.trailing_newlines < 2 {
        "\n\n"
    } else {
        ""
    };
    let event = cutoff_event("cutoff active until removed");
    let mut output = Vec::with_capacity(close.len() + event.len());
    output.extend_from_slice(close.as_bytes());
    output.extend_from_slice(&event);
    Some(Bytes::from(output))
}

/// Clients such as Copilot CLI and Claude Code close the connection as soon as
/// they read the final SSE frame, so the body can be dropped before `pump`
/// sees upstream EOF. Hand the stats task what was observed so far instead of
/// letting the sender drop — which recorded 0 tokens and no TTFT.
impl<S> Drop for StreamState<S> {
    fn drop(&mut self) {
        if let Some(sender) = self.sender.take() {
            let _ = sender.send(StreamSummary {
                head: std::mem::take(&mut self.head),
                tail: std::mem::take(&mut self.tail),
                observed_usage: self
                    .transform
                    .as_ref()
                    .and_then(BodyTransform::observed_usage),
                ttft_ms: self.ttft_ms,
                upstream_end: self.upstream_end,
                bytes_sent: self.bytes_sent,
                answer: self.answer.take().unwrap_or_default(),
            });
        }
    }
}

/// What the finished body stream hands the stats task. `observed_usage` wins
/// when a transform reported real numbers — the translated Anthropic body uses
/// `input_tokens`/`output_tokens`, which older scrapers could not see.
#[derive(Default)]
struct StreamSummary {
    head: Vec<u8>,
    tail: Vec<u8>,
    observed_usage: Option<ScrapedUsage>,
    ttft_ms: Option<u64>,
    /// How the upstream body ended. `Complete` means the routed answer is whole.
    upstream_end: UpstreamEnd,
    /// Bytes handed to the client before the stream ended.
    bytes_sent: u64,
    /// The upstream bytes of the answer, cut at `CAPTURE_TEXT_BYTES`. Empty unless the attempt is in Smart Auto history.
    answer: Vec<u8>,
}

/// How an upstream body ended, as the cancel and failure log lines name it.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub(crate) enum UpstreamEnd {
    /// The hub stopped reading before the upstream body ended.
    #[default]
    Open,
    /// The upstream body ended on its own.
    Complete,
    /// The upstream read failed.
    Error,
    /// A runtime cutoff cancelled the upstream body.
    Cutoff,
}

impl UpstreamEnd {
    fn as_str(self) -> &'static str {
        match self {
            UpstreamEnd::Open => "open",
            UpstreamEnd::Complete => "complete",
            UpstreamEnd::Error => "error",
            UpstreamEnd::Cutoff => "cutoff",
        }
    }
}

fn summary_usage(summary: &StreamSummary) -> ScrapedUsage {
    let scraped = scrape_stream_usage(&summary.head, &summary.tail);
    match summary.observed_usage {
        Some(observed) => ScrapedUsage {
            tokens_in: observed.tokens_in,
            tokens_out: observed.tokens_out,
            cache_read_tokens: observed.cache_read_tokens.max(scraped.cache_read_tokens),
            cache_write_tokens: observed.cache_write_tokens.max(scraped.cache_write_tokens),
        },
        None => scraped,
    }
}

/// True when the upstream answered with an SSE body.
fn is_event_stream(response: &reqwest::Response) -> bool {
    response
        .headers()
        .get("content-type")
        .and_then(|value| value.to_str().ok())
        .is_some_and(|value| value.trim_start().starts_with("text/event-stream"))
}

/// Buffers the upstream chat-completions response and re-renders it in
/// Anthropic Messages shape. Buffering is safe here because this path is
/// non-SSE by construction — `deliver` sends event-stream responses to the
/// frame-at-a-time translator instead — and it is bounded by
/// `MAX_TRANSFORM_BUFFER_BYTES`. Every other route keeps the byte-for-byte
/// streaming path in `build_response`.
// Each input is a separate per-response value the translator needs.
#[allow(
    clippy::too_many_arguments,
    clippy::too_many_lines,
    reason = "The buffered answer is read, learned from and recorded in order; a split would thread the same state through helpers"
)]
async fn build_anthropic_response(
    state: &AppState,
    upstream: reqwest::Response,
    client_path: &str,
    upstream_path: &str,
    model_id: &ModelId,
    attempts_trail: &[String],
    started: Instant,
    plan: &TransformPlan,
    client: Option<String>,
    worker: Option<String>,
    session_id: Option<String>,
    commit: Option<SmartAutoCommit>,
    selection: Option<SelectionEvent>,
    prompt_body: Option<Bytes>,
    routed_by: String,
    request_state: Option<Arc<Extensions>>,
    metadata: RequestMetadata,
) -> Response {
    let upstream_status = upstream.status();
    let reset = reset_hint(&upstream);
    let limit_model = prompt_limit_model(
        state,
        upstream_status,
        upstream.headers(),
        model_id,
        upstream_path,
    );
    let rejected_model = rejected_limit_model(
        state,
        upstream_status,
        upstream.headers(),
        model_id,
        upstream_path,
    );
    let mut response_headers = filter_response_headers(&headermap_from_reqwest(upstream.headers()));
    // The body is rewritten, so any upstream framing/encoding no longer describes it.
    response_headers.remove("content-encoding");
    insert_header(&mut response_headers, "content-type", "application/json");
    insert_header(
        &mut response_headers,
        HEADER_SERVED_MODEL,
        &model_id.qualified(),
    );
    insert_header(
        &mut response_headers,
        HEADER_ATTEMPTS,
        &attempts_trail.join(", "),
    );

    let (raw, upstream_end) = read_upstream_capped_with_cutoffs(
        upstream,
        MAX_TRANSFORM_BUFFER_BYTES,
        state,
        &model_id.profile,
    )
    .await;
    let overflowed = upstream_end == UpstreamEnd::Open;
    if let Some(model) = &limit_model {
        state.learn_prompt_limit(&model_id.profile, model, &raw);
    }
    if let Some(model) = &rejected_model {
        state.learn_rejected_prompt_limit(&model_id.profile, model, &raw);
    }
    learn_image_refusal(state, model_id, upstream_status.as_u16(), &raw);
    let (status, payload) = if upstream_end == UpstreamEnd::Cutoff {
        (
            StatusCode::SERVICE_UNAVAILABLE,
            anthropic::response::error_body(
                StatusCode::SERVICE_UNAVAILABLE.as_u16(),
                "cutoff active until removed",
            ),
        )
    } else if overflowed {
        tracing::warn!(
            "anthropic response exceeded {MAX_TRANSFORM_BUFFER_BYTES} bytes and cannot be translated"
        );
        (
            StatusCode::BAD_GATEWAY,
            anthropic::response::error_body(
                StatusCode::BAD_GATEWAY.as_u16(),
                "upstream response is too large to translate into the anthropic message shape",
            ),
        )
    } else {
        (
            upstream_status,
            // Truncated tool names go back to their originals as the last
            // stage, the same blunt quoted replace every other transform ends
            // with — here it catches the `tool_use.name` the translator just
            // emitted, and any echo of the name elsewhere in the payload.
            plan.names.restore_bytes(anthropic::response::to_anthropic(
                upstream_status.as_u16(),
                &raw,
                &model_id.qualified(),
            )),
        )
    };
    let bytes_sent = payload.len() as u64;

    // Usage is scraped from the OpenAI-shaped body, before translation — the
    // Anthropic `input_tokens`/`output_tokens` names are also handled now, but
    // the upstream shape remains the primary source.
    let usage = scrape_usage(&raw);
    observe_accepted_prompt(
        state,
        model_id,
        upstream_status.as_u16(),
        upstream_path,
        &usage,
    );
    let latency_ms = crate::utils::time::elapsed_ms(started);
    let (attempt, role) = outcome_attempt(selection.as_ref());
    let (data_policy, served_provider, source) = outcome_provider_fields(state, &model_id.profile);
    let outcome = RequestOutcome {
        profile: model_id.profile.clone(),
        model_key: model_id.qualified(),
        status: status.as_u16(),
        ts_ms: 0,
        latency_ms,
        // Buffered replies have no first-token event; treat full latency as TTFT.
        ttft_ms: Some(latency_ms),
        tokens_in: usage.tokens_in,
        tokens_out: usage.tokens_out,
        cache_read_tokens: usage.cache_read_tokens,
        cache_write_tokens: usage.cache_write_tokens,
        uncached_input_tokens: None,
        session_id,
        error: (status.as_u16() >= ERROR_STATUS_MIN).then(|| {
            if overflowed {
                "upstream response too large to translate".to_string()
            } else {
                error_reason(status.as_u16(), &raw)
            }
        }),
        client,
        worker,
        routed_by: Some(routed_by),
        attempt,
        role,
        data_policy,
        served_provider,
        traceparent: metadata.traceparent,
        task_id: metadata.task_id,
        source,
    };
    log_failure(
        &outcome,
        LogPaths {
            client: client_path,
            upstream: upstream_path,
        },
        bytes_sent,
        upstream_end,
    );
    let state_for_stats = state.clone();
    let span_outcome = apm::current()
        .map(|_| apm::Outcome::from_response(outcome.status, outcome.error.as_deref()));
    let answer_attempt = selection.as_ref().and_then(|event| event.attempt.clone());
    let learn_model = model_id.clone();
    let client_path = client_path.to_owned();
    let path = upstream_path.to_owned();
    tokio::spawn(async move {
        note_terminal_health(
            &state_for_stats,
            &learn_model,
            &client_path,
            upstream_status.as_u16(),
            upstream_end,
        );
        let stop = overflowed.then_some(StopCause::HubReject("response too large to translate"));
        let logs = LogPaths {
            client: &client_path,
            upstream: &path,
        };
        log_cancel(&outcome, stop, logs, bytes_sent, upstream_end);
        finish_selection(&state_for_stats, selection, &outcome, stop);
        if let Some(attempt) = answer_attempt {
            save_answer(&state_for_stats, &attempt, &raw);
        }
        state_for_stats.record_outcome(&outcome, request_state.as_ref());
        let reset_ms = warning_reset(&outcome, reset, &raw);
        state_for_stats
            .live_feed()
            .publish_with_reset(&outcome, reset_ms, || state_for_stats.pricing_book());
        if let Some(mut commit) = commit.filter(|_| outcome.error.is_none()) {
            commit.prefix_tokens = outcome.cache_read_tokens + outcome.cache_write_tokens;
            commit.apply(&state_for_stats);
        }
        record_request(
            &state_for_stats,
            &outcome,
            prompt_body.map(|b| (b, logs)),
            reset_ms,
        )
        .await;
    });

    let mut builder = Response::builder().status(status);
    if let Some(result) = span_outcome {
        builder = builder.extension(result);
    }
    if let Some(headers_mut) = builder.headers_mut() {
        *headers_mut = response_headers;
    }
    builder.body(Body::from(payload)).unwrap_or_else(|_| {
        let mut fallback = Response::new(Body::empty());
        *fallback.status_mut() = StatusCode::INTERNAL_SERVER_ERROR;
        fallback
    })
}

/// The upstream model id a Copilot 400 on `upstream_path` may teach a stored prompt limit for,
/// read before the body streams. A compressed body is skipped.
fn prompt_limit_model(
    state: &AppState,
    status: StatusCode,
    headers: &reqwest::header::HeaderMap,
    model_id: &ModelId,
    upstream_path: &str,
) -> Option<String> {
    if !is_copilot_profile(state, model_id) {
        return None;
    }
    rejected_limit_model(state, status, headers, model_id, upstream_path)
}

/// The upstream model id a 400 on `upstream_path` may teach an in-memory prompt limit for, read
/// before the body streams. A Copilot profile teaches only on the paths that speak for its stored limit.
fn rejected_limit_model(
    state: &AppState,
    status: StatusCode,
    headers: &reqwest::header::HeaderMap,
    model_id: &ModelId,
    upstream_path: &str,
) -> Option<String> {
    if status != StatusCode::BAD_REQUEST || is_compressed(headers) {
        return None;
    }
    let upstream_id = upstream_key(state, model_id);
    (!is_copilot_profile(state, model_id) || teaches_stored_limit(upstream_path, &upstream_id))
        .then_some(upstream_id)
}

/// Providers whose chat endpoint rejects `prompt_cache_key` with HTTP 400, each with its API domain.
const PROMPT_CACHE_KEY_REJECTERS: [(&str, &str); 3] = [
    ("groq", "api.groq.com"),
    ("gemini", "generativelanguage.googleapis.com"),
    ("ovh", "ai.cloud.ovh.net"),
];

/// A profile of one of [`PROMPT_CACHE_KEY_REJECTERS`], by provider, profile name or host.
fn rejects_prompt_cache_key(state: &AppState, model_id: &ModelId) -> bool {
    state.config().profile(&model_id.profile).is_some_and(|p| {
        let url = reqwest::Url::parse(&p.base_url).ok();
        let host = url.as_ref().and_then(reqwest::Url::host_str);
        PROMPT_CACHE_KEY_REJECTERS.iter().any(|(provider, domain)| {
            p.provider
                .as_deref()
                .is_some_and(|v| v.eq_ignore_ascii_case(provider))
                || p.name.eq_ignore_ascii_case(provider)
                || host.is_some_and(|host| {
                    host.strip_suffix(domain)
                        .is_some_and(|sub| sub.is_empty() || sub.ends_with('.'))
                })
        })
    })
}

fn is_copilot_profile(state: &AppState, model_id: &ModelId) -> bool {
    state
        .config()
        .profile(&model_id.profile)
        .is_some_and(|found| found.copilot.is_some())
}

/// Whether `model_id`'s profile gets Bedrock-style `cache_control` breakpoints on chat
/// completions: `LLM_HUB_<NAME>_BEDROCK_CHAT_CACHE` when set, otherwise auto-detected for any
/// non-Copilot profile (the caller already checks the model id against the Bedrock Claude shape).
/// Never gated by profile name.
fn bedrock_chat_cache_profile(state: &AppState, model_id: &ModelId) -> bool {
    state
        .config()
        .profile(&model_id.profile)
        .is_some_and(|p| p.bedrock_chat_cache.unwrap_or_else(|| p.copilot.is_none()))
}

/// True when a rejection on `upstream_path` speaks for `upstream_id`'s stored limit: native
/// `/v1/messages` and `count_tokens` for Claude, `/responses` for any other model.
fn teaches_stored_limit(upstream_path: &str, upstream_id: &str) -> bool {
    let path = bare_path(upstream_path);
    if upstream_id.starts_with(CLAUDE_MODEL_PREFIX) {
        path == MESSAGES_ENDPOINT || path == NATIVE_COUNT_TOKENS_PATH
    } else {
        path == RESPONSES_ENDPOINT
    }
}

/// Reads an upstream body into memory, stopping once `cap` is exceeded.
/// A read error ends the read with whatever arrived, which the translator then renders as an error.
pub(crate) async fn read_upstream_capped(
    upstream: reqwest::Response,
    cap: usize,
) -> (Vec<u8>, UpstreamEnd) {
    let mut stream = upstream.bytes_stream();
    read_upstream_stream_capped(&mut stream, cap).await
}

async fn read_upstream_capped_with_cutoffs(
    upstream: reqwest::Response,
    cap: usize,
    state: &AppState,
    scope: &str,
) -> (Vec<u8>, UpstreamEnd) {
    let mut stream = upstream.bytes_stream();
    let mut buffered: Vec<u8> = Vec::new();
    loop {
        let chunk = tokio::select! {
            chunk = stream.next() => chunk,
            () = state.cutoffs().wait_for_active(scope) => return (buffered, UpstreamEnd::Cutoff),
        };
        let Some(chunk) = chunk else {
            return (buffered, UpstreamEnd::Complete);
        };
        let Ok(bytes) = chunk else {
            return (buffered, UpstreamEnd::Error);
        };
        buffered.extend_from_slice(&bytes);
        if buffered.len() > cap {
            return (buffered, UpstreamEnd::Open);
        }
    }
}

async fn read_upstream_stream_capped<S>(stream: &mut S, cap: usize) -> (Vec<u8>, UpstreamEnd)
where
    S: futures_util::Stream<Item = reqwest::Result<Bytes>> + Unpin,
{
    let mut buffered = Vec::new();
    while let Some(chunk) = stream.next().await {
        let Ok(bytes) = chunk else {
            return (buffered, UpstreamEnd::Error);
        };
        buffered.extend_from_slice(&bytes);
        if buffered.len() > cap {
            return (buffered, UpstreamEnd::Open);
        }
    }
    (buffered, UpstreamEnd::Complete)
}

/// Writes the request row, then the prompt shape of a Messages or chat-completions request beside it.
/// The json store returns no row id, so it writes no shape.
async fn record_request(
    state: &AppState,
    outcome: &RequestOutcome,
    prompt: Option<(Bytes, LogPaths<'_>)>,
    reset_ms: Option<u64>,
) {
    let Some(store) = state.store() else {
        return;
    };
    match store.record_with_reset(outcome, reset_ms) {
        Ok(Some(request_id)) => {
            if let Some((body, paths)) = prompt {
                record_prompt_shape(state.clone(), request_id, body, outcome, paths).await;
            }
        }
        Ok(None) => {}
        Err(e) => tracing::warn!("store record failed: {e}"),
    }
}

/// Reads the shape in `spawn_blocking`, off the runtime threads, then writes it for `request_id`.
async fn record_prompt_shape(
    state: AppState,
    request_id: i64,
    body: Bytes,
    outcome: &RequestOutcome,
    paths: LogPaths<'_>,
) {
    let model = outcome.model_key.clone();
    let peer = outcome.source.as_deref() == Some("peer");
    let client = ApiShape::from_upstream_path(paths.client);
    let upstream = ApiShape::from_upstream_path(paths.upstream);
    let written = tokio::task::spawn_blocking(move || {
        let Ok(parsed) = serde_json::from_slice::<Value>(&body) else {
            return Ok(());
        };
        let (Some(shape), Some(store)) = (PromptShape::from_value(&parsed), state.store()) else {
            return Ok(());
        };
        let evidence = response_evidence(&state, &model, peer, client, upstream, &parsed);
        store.record_shape_with_evidence(request_id, &shape, Some(&evidence.to_string()))
    })
    .await;
    match written {
        Ok(Ok(())) => {}
        Ok(Err(e)) => tracing::warn!("store record shape failed: {e}"),
        Err(e) => tracing::warn!("prompt shape task failed: {e}"),
    }
}

fn response_evidence(
    state: &AppState,
    model: &str,
    peer: bool,
    client: Option<ApiShape>,
    upstream: Option<ApiShape>,
    body: &Value,
) -> Value {
    let endpoint = |shape| match shape {
        ApiShape::Messages => MESSAGES_ENDPOINT,
        ApiShape::ChatCompletions => CHAT_ENDPOINT,
        ApiShape::Responses => RESPONSES_ENDPOINT,
    };
    let id = ModelId::parse(model);
    let needs_responses = id.as_ref().and_then(|id| {
        (client == Some(ApiShape::ChatCompletions)).then(|| azure_tools_need_responses(id, body))
    });
    let copilot = !peer && id.as_ref().is_some_and(|id| is_copilot_profile(state, id));
    let price = copilot.then(|| {
        crate::services::pricing::price_card_json(state.pricing_book().price_card_for(model))
    });
    serde_json::json!({
        "client_endpoint": client.map(endpoint),
        "upstream_endpoint": upstream.map(endpoint),
        "azure_tools_need_responses": needs_responses,
        "billing_quota": copilot.then_some("premium_interactions"),
        "price_card": price,
    })
}

#[allow(
    clippy::too_many_arguments,
    reason = "The failure record takes the attempt's values one by one, as the attempt loop holds them"
)]
fn record_failure(
    state: &AppState,
    model_id: &ModelId,
    status: u16,
    started: Instant,
    reason: String,
    client: Option<String>,
    worker: Option<String>,
    session_id: Option<String>,
    routed_by: String,
    metadata: RequestMetadata,
    selection: Option<&SelectionEvent>,
    paths: LogPaths<'_>,
    request_state: Option<&Arc<Extensions>>,
) {
    let latency_ms = crate::utils::time::elapsed_ms(started);
    let (attempt, role) = outcome_attempt(selection);
    let (data_policy, served_provider, source) = outcome_provider_fields(state, &model_id.profile);
    let outcome = RequestOutcome {
        profile: model_id.profile.clone(),
        model_key: model_id.qualified(),
        status: if status == 0 { 599 } else { status },
        ts_ms: 0,
        latency_ms,
        ttft_ms: None,
        tokens_in: 0,
        tokens_out: 0,
        cache_read_tokens: 0,
        cache_write_tokens: 0,
        uncached_input_tokens: None,
        error: Some(reason),
        client,
        session_id,
        worker,
        routed_by: Some(routed_by),
        attempt,
        role,
        data_policy,
        served_provider,
        traceparent: metadata.traceparent,
        task_id: metadata.task_id,
        source,
    };
    let upstream_end = if status == 0 {
        UpstreamEnd::Error
    } else {
        UpstreamEnd::Complete
    };
    log_failure(&outcome, paths, 0, upstream_end);
    state.record_outcome(&outcome, request_state);
    state.publish_live(&outcome);
    if let Some(store) = state.store() {
        let _ = store.record(&outcome);
    }
}

fn oversized_request_headers(
    headers: &HeaderMap,
    profile: &ProfileConfig,
) -> Result<HeaderMap, AppError> {
    let mut forwarded = filter_request_headers(headers);
    if profile.peer.is_some() {
        prepare_peer_headers(&mut forwarded, profile)
            .map_err(|error| AppError::Rejected(StatusCode::LOOP_DETECTED, error))?;
    }
    Ok(forwarded)
}

/// The oversized body is streamed unchanged, so the upstream would receive the alias name.
fn reject_oversized_alias(state: &AppState, model: &str) -> Result<(), AppError> {
    if state.resolve_alias(model).is_none() {
        return Ok(());
    }
    Err(AppError::BadRequest(format!(
        "request body is too large to rewrite the alias \"{model}\": send the full <profile>/<model> id"
    )))
}

async fn passthrough_oversized(
    state: &AppState,
    method: Method,
    path_and_query: &str,
    headers: &HeaderMap,
    buffered: Bytes,
    rest: axum::body::BodyDataStream,
) -> Result<Response, AppError> {
    // Model extraction needs the JSON prefix; for oversized bodies we try the
    // buffered prefix, which contains the model field in practice.
    let model = extract_model_prefix(&buffered).ok_or_else(|| {
        AppError::BadRequest("could not find \"model\" in request body prefix".to_string())
    })?;
    let config = state.config();
    reject_oversized_alias(state, &model)?;
    let model_id = parse_model_or_400(&config, &model)?;

    // NOTE: the model field is NOT rewritten in oversized mode (body is not
    // re-serialized); upstreams that reject unknown model ids will 404.
    // Documented limitation — replay cap exists to bound memory.
    let profile = config
        .profile(&model_id.profile)
        .ok_or_else(|| AppError::BadRequest(format!("unknown profile: {}", model_id.profile)))?;
    let client = state
        .client(&profile.name)
        .ok_or_else(|| AppError::Internal("no client for profile".to_string()))?;
    state
        .managed()
        .ensure_running(profile)
        .await
        .map_err(AppError::UpstreamUnavailable)?;
    let lease = match LocalModel::acquire(state.local_pool(), profile, &model_id.model)
        .await
        .map_err(AppError::UpstreamUnavailable)?
    {
        LocalModel::NotLocal => None,
        LocalModel::Leased(lease) => Some(lease),
        LocalModel::NoRoom(message) => {
            let headers = [(axum::http::header::CONTENT_TYPE, JSON_CONTENT_TYPE)];
            let reply = (
                StatusCode::SERVICE_UNAVAILABLE,
                headers,
                no_room_body(&message),
            );
            return Ok(axum::response::IntoResponse::into_response(reply));
        }
    };

    let upstream_path = path_and_query.strip_prefix("/v1").unwrap_or(path_and_query);
    let mut forwarded = oversized_request_headers(headers, profile)?;
    let (base, copilot_bearer) = upstream_auth::resolve(
        state,
        &client,
        profile,
        upstream_path,
        &buffered,
        &mut forwarded,
    )
    .await
    .map_err(AppError::UpstreamUnavailable)?;
    let base = lease.as_ref().map_or(base, local_api_base);
    let url = upstream_url(&base, upstream_path, profile);

    let combined = futures_util::stream::iter(vec![Ok::<Bytes, axum::Error>(buffered)]).chain(rest);
    let mut request = client
        .request(method, url)
        .headers(to_reqwest_headers(&forwarded))
        .body(reqwest::Body::wrap_stream(combined));
    for (name, value) in &profile.extra_headers {
        request = request.header(name, value);
    }

    let response = request
        .send()
        .await
        .map_err(|e| AppError::UpstreamUnavailable(e.to_string()))?;
    reject_peer_html(profile, upstream_path, &response).map_err(AppError::UpstreamUnavailable)?;
    if let Some(lease) = lease.as_ref() {
        lease.record_status(response.status());
    }
    let response = match lease {
        Some(lease) => hold_lease(response, lease),
        None => response,
    };
    // A streamed body cannot be replayed, so a rejected Copilot session is only dropped.
    upstream_auth::invalidate_if_unauthorized(
        state,
        &profile.name,
        response.status(),
        copilot_bearer.as_deref(),
    )
    .await;
    let started = Instant::now();
    Ok(build_response(
        state,
        response,
        bare_path(path_and_query),
        upstream_path,
        &model_id,
        &[model_id.qualified()],
        started,
        None,
        client_signature(headers),
        worker_key(state, headers),
        claude_code_session_id(headers),
        None,
        None,
        None,
        ROUTED_BY_PINNED.to_owned(),
        None,
        None,
        RequestMetadata {
            traceparent: traceparent(headers),
            task_id: task_id(headers),
        },
    ))
}

/// Reads the body up to `cap` bytes. Returns (buffered, Some(rest)) when the
/// body exceeds the cap — the caller must stream `buffered + rest` through.
pub(crate) async fn read_body_capped(
    body: Body,
    cap: usize,
) -> Result<(Bytes, Option<axum::body::BodyDataStream>), AppError> {
    let mut stream = body.into_data_stream();
    let mut buffered: Vec<u8> = Vec::new();
    while let Some(chunk) = stream.next().await {
        let chunk = chunk.map_err(|e| AppError::BadRequest(format!("body read error: {e}")))?;
        buffered.extend_from_slice(&chunk);
        if buffered.len() > cap {
            return Ok((Bytes::from(buffered), Some(stream)));
        }
    }
    Ok((Bytes::from(buffered), None))
}

/// The 413 for a request whose declared `Content-Length` is over `limit`. Checked before the body is buffered.
/// A missing or unparsable length passes here; `read_body_capped` still bounds it by the replay cap.
fn oversized_body_response(headers: &HeaderMap, limit: usize) -> Option<Response> {
    let declared: u64 = header_value(headers, "content-length")
        .trim()
        .parse()
        .ok()?;
    if declared <= u64::try_from(limit).unwrap_or(u64::MAX) {
        return None;
    }
    let body = serde_json::json!({ "error": {
        "message": format!(
            "request body is {declared} bytes, over the {limit} byte limit (LLM_HUB_MAX_REQUEST_BODY_BYTES)"
        ),
        "type": "request_too_large",
    }});
    Some(axum::response::IntoResponse::into_response((
        StatusCode::PAYLOAD_TOO_LARGE,
        axum::Json(body),
    )))
}

fn extract_model_prefix(buffered: &Bytes) -> Option<String> {
    let text = String::from_utf8_lossy(buffered);
    let pos = text.find("\"model\"")?;
    let after = &text[pos + "\"model\"".len()..];
    let start = after.find('"')? + 1;
    let end = after[start..].find('"')? + start;
    Some(after[start..end].to_string())
}

fn reset_hint(upstream: &reqwest::Response) -> Option<u64> {
    if upstream.status().as_u16() < ERROR_STATUS_MIN {
        return None;
    }
    let now = unix_ms_now();
    let (wait, _) = reset_after(upstream.headers(), now)?;
    if wait >= HINT_CAP {
        return None;
    }
    u64::try_from(now)
        .ok()?
        .checked_add(u64::try_from(wait.as_millis()).ok()?)
}

fn warning_reset(outcome: &RequestOutcome, hint: Option<u64>, raw: &[u8]) -> Option<u64> {
    use crate::services::error_class::{ErrorClass, classify, provider_reset};
    let message = outcome.error.as_deref()?;
    if !matches!(
        classify(Some(message), outcome.status),
        ErrorClass::Quota | ErrorClass::Budget | ErrorClass::Entitlement
    ) {
        return None;
    }
    hint.or_else(|| {
        let body = serde_json::from_slice(&crate::utils::decode::decode_body(raw)).ok()?;
        provider_reset(&body, message, now_ms())
    })
}

/// Short, human-readable reason for a failed upstream body: the JSON
/// `error.message` / `message` / `detail` when present, else the raw text.
fn error_reason(status: u16, body: &[u8]) -> String {
    use crate::services::error_class::{ErrorClass, classify};
    let body = crate::utils::decode::decode_body(body);
    let text = String::from_utf8_lossy(&body);
    let trimmed = text.trim();
    let from_json = serde_json::from_str::<Value>(trimmed).ok().and_then(|v| {
        let error = v.get("error");
        let message = error
            .and_then(|e| e.get("message"))
            .or(error)
            .or_else(|| v.get("message"))
            .or_else(|| v.get("detail"))
            .and_then(|m| match m {
                Value::String(s) => Some(s.clone()),
                Value::Null => None,
                other => Some(other.to_string()),
            })?;
        if classify(Some(&message), status) == ErrorClass::Real {
            match classify(Some(trimmed), status) {
                ErrorClass::Quota | ErrorClass::Entitlement => {
                    return Some(format!("Provider quota exceeded: {message}"));
                }
                ErrorClass::Budget => return Some(format!("Budget exceeded: {message}")),
                ErrorClass::InvalidModel => return Some(format!("Invalid model: {message}")),
                ErrorClass::Real
                | ErrorClass::Recovered
                | ErrorClass::Unsupported
                | ErrorClass::Unavailable => {}
            }
        }
        Some(message)
    });
    let reason = from_json.unwrap_or_else(|| trimmed.to_string());
    let reason = if reason.is_empty() {
        // e.g. a backend with no handler for the path (the MLX proxy used to
        // 404 every /v1/chat/completions this way) -- the status is all there is.
        format!("HTTP {status} with empty body from upstream")
    } else {
        reason
    };
    reason.chars().take(ERROR_REASON_MAX_CHARS).collect()
}

fn log_failure(
    outcome: &RequestOutcome,
    paths: LogPaths<'_>,
    bytes_sent: u64,
    upstream_end: UpstreamEnd,
) {
    if let Some(reason) = &outcome.error {
        tracing::warn!(
            model = %outcome.model_key,
            client_path = paths.client,
            upstream_path = paths.upstream,
            status = outcome.status,
            latency_ms = outcome.latency_ms,
            bytes_sent,
            upstream_end = upstream_end.as_str(),
            "request failed: {reason}"
        );
    }
}

fn append_head(head: &mut Vec<u8>, bytes: &Bytes) {
    let room = USAGE_SCRAPE_HEAD_BYTES.saturating_sub(head.len());
    head.extend_from_slice(&bytes[..room.min(bytes.len())]);
}

fn append_tail(tail: &mut Vec<u8>, bytes: &Bytes) {
    tail.extend_from_slice(bytes);
    let overflow = tail.len().saturating_sub(USAGE_SCRAPE_TAIL_BYTES);
    if overflow > 0 {
        tail.drain(..overflow);
    }
}

// --- small adapters ---

fn header_value(headers: &HeaderMap, name: &str) -> String {
    headers
        .get(name)
        .and_then(|v| v.to_str().ok())
        .unwrap_or_default()
        .to_lowercase()
}

fn insert_header(headers: &mut HeaderMap, name: &'static str, value: &str) {
    if let Ok(header_value) = HeaderValue::from_str(value) {
        headers.insert(HeaderName::from_static(name), header_value);
    }
}

fn to_reqwest_headers(headers: &HeaderMap) -> reqwest::header::HeaderMap {
    let mut out = reqwest::header::HeaderMap::with_capacity(headers.len());
    for (name, value) in headers {
        if let (Ok(n), Ok(v)) = (
            reqwest::header::HeaderName::from_bytes(name.as_str().as_bytes()),
            reqwest::header::HeaderValue::from_bytes(value.as_bytes()),
        ) {
            out.append(n, v);
        }
    }
    out
}

fn headermap_from_reqwest(headers: &reqwest::header::HeaderMap) -> HeaderMap {
    let mut out = HeaderMap::with_capacity(headers.len());
    for (name, value) in headers {
        if let (Ok(n), Ok(v)) = (
            HeaderName::from_bytes(name.as_str().as_bytes()),
            HeaderValue::from_bytes(value.as_bytes()),
        ) {
            out.append(n, v);
        }
    }
    out
}

#[cfg(test)]
mod tests {
    #[test]
    fn a_model_its_profile_excludes_is_not_found() {
        let vars = std::collections::HashMap::from([
            ("LLM_HUB_PROFILES".to_string(), "groq".to_string()),
            (
                "LLM_HUB_GROQ_BASE_URL".to_string(),
                "https://api.groq.com/openai/v1".to_string(),
            ),
            (
                "LLM_HUB_GROQ_EXCLUDE_MODELS".to_string(),
                "gpt-4*".to_string(),
            ),
        ]);
        let config = crate::configs::HubConfig::from_map(&vars).unwrap();

        let err = super::parse_model_or_400(&config, "groq/gpt-4o").unwrap_err();
        assert!(matches!(err, AppError::NotFound(_)), "{err:?}");
        let err = super::parse_model_or_400(&config, "groq/gpt-4o[1m]").unwrap_err();
        assert!(matches!(err, AppError::NotFound(_)), "{err:?}");
        assert!(super::parse_model_or_400(&config, "groq/llama-3").is_ok());
    }

    #[test]
    fn a_model_outside_its_profile_allowlist_is_not_found() {
        let vars = std::collections::HashMap::from([
            ("LLM_HUB_PROFILES".to_string(), "orfree".to_string()),
            (
                "LLM_HUB_ORFREE_BASE_URL".to_string(),
                "https://openrouter.ai/api/v1".to_string(),
            ),
            ("LLM_HUB_ORFREE_MODELS".to_string(), "*:free".to_string()),
        ]);
        let config = crate::configs::HubConfig::from_map(&vars).unwrap();

        for paid in [
            "orfree/minimax/minimax-m2.5",
            "orfree/anthropic/claude-opus-4.5",
        ] {
            let err = super::parse_model_or_400(&config, paid).unwrap_err();
            assert!(matches!(err, AppError::NotFound(_)), "{err:?}");
        }
        assert!(super::parse_model_or_400(&config, "orfree/minimax/minimax-m2.5:free").is_ok());
    }

    use std::collections::{BTreeMap, BTreeSet, HashMap};
    use std::time::Duration;

    use futures_util::stream::{self, BoxStream, StreamExt as _};

    use super::*;
    use crate::services::store::Store;

    #[test]
    fn peer_headers_reject_loops_and_excess_hops() {
        let profile = HubConfig::from_map(&HashMap::from([
            (
                "LLM_HUB_PEER_BASE_URL".to_owned(),
                "https://peer.example".to_owned(),
            ),
            ("LLM_HUB_PEER_PEER".to_owned(), "true".to_owned()),
        ]))
        .unwrap()
        .profiles
        .remove(0);
        let mut headers = HeaderMap::new();
        prepare_peer_headers(&mut headers, &profile).unwrap();
        assert_eq!(headers.get(crate::services::peer::HOP_HEADER).unwrap(), "1");
        assert_eq!(
            headers.get(crate::services::peer::VIA_HEADER).unwrap(),
            "https://peer.example"
        );
        assert!(prepare_peer_headers(&mut headers, &profile).is_err());
        headers.remove(crate::services::peer::VIA_HEADER);
        headers.insert(
            crate::services::peer::HOP_HEADER,
            HeaderValue::from_static("2"),
        );
        assert!(
            prepare_peer_headers(&mut headers, &profile)
                .unwrap_err()
                .contains("hop limit")
        );
    }

    async fn mount_peer_routes(upstream: &wiremock::MockServer) {
        use serde_json::json;
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, ResponseTemplate};

        Mock::given(method("GET"))
            .and(path("/healthz"))
            .respond_with(ResponseTemplate::new(200))
            .mount(upstream)
            .await;
        Mock::given(method("GET"))
            .and(path("/v1/models"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "data": [{
                    "id": "copilot/model",
                    "supported_endpoints": ["/chat/completions"]
                }]
            })))
            .mount(upstream)
            .await;
        Mock::given(method("POST"))
            .and(path("/v1/chat/completions"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "id": "chatcmpl-1",
                "choices": [{"message": {"role": "assistant", "content": "ok"}}]
            })))
            .mount(upstream)
            .await;
        Mock::given(method("GET"))
            .and(path("/api/providers/health"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "providers": [{"models": ["copilot/model"], "data_policy": "no-train"}]
            })))
            .mount(upstream)
            .await;
    }

    #[tokio::test]
    async fn peer_url_forms_route_chat_stream_and_discovery_through_v1() {
        use serde_json::json;
        use wiremock::MockServer;

        for suffix in ["", "/", "/v1"] {
            let upstream = MockServer::start().await;
            mount_peer_routes(&upstream).await;
            let config = HubConfig::from_map(&HashMap::from([
                ("LLM_HUB_PROFILES".into(), "peer".into()),
                (
                    "LLM_HUB_PEER_BASE_URL".into(),
                    format!("{}{}", upstream.uri(), suffix),
                ),
                ("LLM_HUB_PEER_PEER".into(), "true".into()),
            ]))
            .unwrap();
            let state = AppState::with_seams(
                config,
                None,
                Arc::new(
                    crate::services::memory_credential_store::MemoryCredentialStore::default(),
                ),
                Arc::new(crate::services::fake_gh_cli::FakeGhCli::new(
                    crate::services::gh_cli::GhOutcome::Token("gho_test".into()),
                )),
            )
            .unwrap();
            let catalog = crate::routes::models::refresh_models(&state).await;
            assert!(
                catalog["data"]
                    .as_array()
                    .is_some_and(|models| !models.is_empty()),
                "{suffix}: {catalog}"
            );
            let snapshot = state.peer_snapshot("peer").unwrap();
            assert!(snapshot.reachable, "{suffix}: {}", snapshot.message);
            assert_eq!(snapshot.policy_for("copilot/model"), DataPolicy::NoTrain);

            for stream in [false, true] {
                let mut headers = HeaderMap::new();
                headers.insert(
                    crate::services::data_policy::DATA_POLICY_HEADER,
                    HeaderValue::from_static("no-train"),
                );
                let body = Bytes::from(
                    json!({
                        "model": "peer/copilot/model",
                        "messages": [{"role": "user", "content": "hi"}],
                        "stream": stream
                    })
                    .to_string(),
                );
                let response = attempt_loop(
                    &state,
                    Method::POST,
                    "/v1/chat/completions",
                    &headers,
                    body,
                    RouteKind::OpenAi,
                )
                .await
                .unwrap();
                assert_eq!(
                    response.status(),
                    StatusCode::OK,
                    "{suffix}: stream={stream}"
                );
                let _ = axum::body::to_bytes(response.into_body(), usize::MAX)
                    .await
                    .unwrap();
            }
            let requests = upstream.received_requests().await.unwrap();
            assert!(
                requests
                    .iter()
                    .all(|request| request.url.path() != "/chat/completions")
            );
            let inference = requests
                .iter()
                .filter(|request| request.url.path() == "/v1/chat/completions")
                .filter(|request| {
                    request
                        .headers
                        .contains_key(crate::services::peer::HOP_HEADER)
                })
                .collect::<Vec<_>>();
            assert_eq!(inference.len(), 2);
            assert!(inference.iter().all(|request| {
                request.headers[crate::services::peer::HOP_HEADER] == "1"
                    && request.headers[crate::services::peer::VIA_HEADER] == upstream.uri()
                    && request.headers[crate::services::data_policy::DATA_POLICY_HEADER]
                        == "no-train"
            }));
        }
    }

    #[tokio::test]
    async fn peer_html_completion_fails_with_web_page_hint() {
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let upstream = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/v1/chat/completions"))
            .respond_with(ResponseTemplate::new(200).set_body_raw("<html>UI</html>", "text/html"))
            .mount(&upstream)
            .await;
        let state = AppState::with_seams(
            HubConfig::from_map(&HashMap::from([
                ("LLM_HUB_PROFILES".into(), "peer".into()),
                ("LLM_HUB_PEER_BASE_URL".into(), upstream.uri()),
                ("LLM_HUB_PEER_PEER".into(), "true".into()),
            ]))
            .unwrap(),
            None,
            Arc::new(crate::services::memory_credential_store::MemoryCredentialStore::default()),
            Arc::new(crate::services::fake_gh_cli::FakeGhCli::new(
                crate::services::gh_cli::GhOutcome::Token("gho_test".into()),
            )),
        )
        .unwrap();
        let body = Bytes::from_static(
            br#"{"model":"peer/model","messages":[{"role":"user","content":"hi"}]}"#,
        );
        let error = attempt_loop(
            &state,
            Method::POST,
            "/v1/chat/completions",
            &HeaderMap::new(),
            body,
            RouteKind::OpenAi,
        )
        .await
        .unwrap_err();
        assert!(
            matches!(
                &error,
                AppError::UpstreamUnavailable(message) if message.contains("web page, not the API")
            ),
            "{error:?}"
        );
    }

    #[test]
    fn peer_upstream_url_restores_v1_only_for_hub_root_bases() {
        let peer = HubConfig::from_map(&HashMap::from([
            (
                "LLM_HUB_PEER_BASE_URL".to_owned(),
                "https://peer.example".to_owned(),
            ),
            ("LLM_HUB_PEER_PEER".to_owned(), "true".to_owned()),
        ]))
        .unwrap()
        .profiles
        .remove(0);
        let plain = HubConfig::from_map(&HashMap::from([(
            "LLM_HUB_PLAIN_BASE_URL".to_owned(),
            "https://plain.test/v1".to_owned(),
        )]))
        .unwrap()
        .profiles
        .remove(0);

        assert_eq!(
            upstream_url("https://peer.example", "/chat/completions", &peer),
            "https://peer.example/v1/chat/completions"
        );
        assert_eq!(
            upstream_url("https://peer.example/", "/chat/completions", &peer),
            "https://peer.example/v1/chat/completions"
        );
        assert_eq!(
            upstream_url("https://peer.example", "/v1/messages", &peer),
            "https://peer.example/v1/messages"
        );
        assert_eq!(
            upstream_url("https://peer.example/v1", "/chat/completions", &peer),
            "https://peer.example/v1/chat/completions"
        );
        assert_eq!(
            upstream_url("https://plain.test/v1", "/chat/completions", &plain),
            "https://plain.test/v1/chat/completions"
        );
    }

    #[test]
    fn no_train_policy_keeps_only_eligible_attempts_and_503s_an_empty_chain() {
        let vars = HashMap::from([
            ("LLM_HUB_PROFILES".to_owned(), "train,private".to_owned()),
            (
                "LLM_HUB_TRAIN_BASE_URL".to_owned(),
                "https://train.test/v1".to_owned(),
            ),
            (
                "LLM_HUB_TRAIN_DATA_POLICY".to_owned(),
                "may-train".to_owned(),
            ),
            (
                "LLM_HUB_PRIVATE_BASE_URL".to_owned(),
                "https://private.test/v1".to_owned(),
            ),
            (
                "LLM_HUB_PRIVATE_DATA_POLICY".to_owned(),
                "no-train".to_owned(),
            ),
        ]);
        let config = HubConfig::from_map(&vars).unwrap();
        let mut headers = HeaderMap::new();
        headers.insert(
            crate::services::data_policy::DATA_POLICY_HEADER,
            HeaderValue::from_static("no-train"),
        );
        let chain = vec![
            ModelId::parse("train/model").unwrap(),
            ModelId::parse("private/model").unwrap(),
        ];

        let runtime_dir = tempfile::tempdir().unwrap();
        let state = AppState::new_in(
            config.clone(),
            None,
            crate::HubRuntime::in_dir(runtime_dir.path(), vars),
        )
        .unwrap();
        let filtered = filter_data_policy(&state, &config, chain, &headers).unwrap();

        assert_eq!(filtered, vec![ModelId::parse("private/model").unwrap()]);
        let error = filter_data_policy(
            &state,
            &config,
            vec![ModelId::parse("train/model").unwrap()],
            &headers,
        )
        .unwrap_err();
        assert!(matches!(
            error,
            AppError::Rejected(StatusCode::SERVICE_UNAVAILABLE, _)
        ));
    }

    #[test]
    fn request_metadata_accepts_valid_trace_and_task_headers() {
        let trace = "00-4bf92f3577b34da6a3ce929d0e0e4736-00f067aa0ba902b7-01";
        let mut headers = HeaderMap::new();
        headers.insert(HEADER_TRACEPARENT, HeaderValue::from_static(trace));
        headers.insert(HEADER_TASK_ID, HeaderValue::from_static("task-42.prod"));

        assert_eq!(traceparent(&headers).as_deref(), Some(trace));
        assert_eq!(task_id(&headers).as_deref(), Some("task-42.prod"));
    }

    #[test]
    fn request_metadata_rejects_invalid_headers() {
        let cases = [
            "00-00000000000000000000000000000000-00f067aa0ba902b7-01",
            "00-4bf92f3577b34da6a3ce929d0e0e4736-0000000000000000-01",
            "ff-4bf92f3577b34da6a3ce929d0e0e4736-00f067aa0ba902b7-01",
            "00-xyz92f3577b34da6a3ce929d0e0e4736-00f067aa0ba902b7-01",
        ];
        for value in cases {
            let mut headers = HeaderMap::new();
            headers.insert(HEADER_TRACEPARENT, HeaderValue::from_static(value));
            assert_eq!(traceparent(&headers), None, "accepted {value}");
        }
        let mut headers = HeaderMap::new();
        headers.insert(HEADER_TASK_ID, HeaderValue::from_static("bad task"));
        assert_eq!(task_id(&headers), None);
    }

    #[test]
    fn timeout_reason_matches_bare_and_prefixed_forms() {
        assert!(is_timeout_reason("timeout"));
        assert!(is_timeout_reason("timeout: first byte"));
        assert!(!is_timeout_reason("request timed out"));
        assert!(!is_timeout_reason("timeout_error"));
    }

    #[test]
    fn body_limit_refuses_oversized_content_length() {
        let mut headers = HeaderMap::new();
        let limit = crate::consts::DEFAULT_MAX_REQUEST_BODY_BYTES;
        headers.insert(
            "content-length",
            HeaderValue::from_str(&(limit + 1).to_string()).unwrap(),
        );
        let refused = oversized_body_response(&headers, limit)
            .expect("an over-limit Content-Length is refused");
        assert_eq!(refused.status(), StatusCode::PAYLOAD_TOO_LARGE);
    }

    #[test]
    fn body_limit_passes_undersized_and_missing_content_length() {
        let limit = crate::consts::DEFAULT_MAX_REQUEST_BODY_BYTES;
        let mut headers = HeaderMap::new();
        headers.insert(
            "content-length",
            HeaderValue::from_str(&limit.to_string()).unwrap(),
        );
        assert!(
            oversized_body_response(&headers, limit).is_none(),
            "exactly at the limit passes"
        );
        headers.insert("content-length", HeaderValue::from_static("1024"));
        assert!(oversized_body_response(&headers, limit).is_none());
        assert!(
            oversized_body_response(&HeaderMap::new(), limit).is_none(),
            "no length header passes"
        );
    }

    const KEEPALIVE: Duration = Duration::from_millis(25);
    /// Comfortably longer than `KEEPALIVE`, so the idle branch fires at least
    /// twice without the test depending on exact scheduler timing.
    const SILENCE_MS: u64 = 120;

    type TestStream = BoxStream<'static, reqwest::Result<Bytes>>;

    #[test]
    fn count_tokens_on_native_claude_model_keeps_v1_prefix() {
        let native = UpstreamModel {
            upstream_id: "claude-opus-5.5".into(),
            native_messages: true,
        };
        let translated = UpstreamModel {
            upstream_id: "gpt-6-luna".into(),
            native_messages: false,
        };

        let routed = native_count_tokens_path("/v1/messages/count_tokens?beta=true", Some(&native));

        assert_eq!(
            routed.map(UpstreamPath::as_str),
            Some(NATIVE_COUNT_TOKENS_PATH)
        );
        assert!(native_count_tokens_path("/v1/messages/count_tokens", Some(&translated)).is_none());
        assert!(native_count_tokens_path("/v1/chat/completions", Some(&native)).is_none());
        assert!(native_count_tokens_path("/v1/messages/count_tokens", None).is_none());
    }

    /// Upstream that sleeps `delay_ms` before handing over each payload, which
    /// is what gives `pump` a real idle gap to react to.
    fn slow_stream(steps: Vec<(u64, &'static str)>) -> TestStream {
        stream::unfold(steps.into_iter(), |mut steps| async move {
            let (delay_ms, payload) = steps.next()?;
            tokio::time::sleep(Duration::from_millis(delay_ms)).await;
            Some((Ok(Bytes::from_static(payload.as_bytes())), steps))
        })
        .boxed()
    }

    fn state_for(
        inner: TestStream,
        keepalive: Option<Duration>,
        sender: Option<tokio::sync::oneshot::Sender<StreamSummary>>,
    ) -> StreamState<TestStream> {
        StreamState {
            inner,
            head: Vec::new(),
            tail: Vec::new(),
            transform: None,
            sender,
            ended: false,
            started: Instant::now(),
            ttft_ms: None,
            keepalive,
            watchdog: None,
            last_upstream: Instant::now(),
            watchdog_model: None,
            upstream_end: UpstreamEnd::Open,
            bytes_sent: 0,
            trailing_newlines: 2,
            answer: None,
            cutoffs: Arc::new(crate::services::cutoffs::Cutoffs::new()),
            cutoff_scope: "test".to_owned(),
            is_sse: true,
        }
    }

    #[test]
    fn a_routed_commit_needs_a_2xx_status() {
        let signals = TurnSignals::from_body(
            "/chat/completions",
            &serde_json::json!({}),
            0,
            Some("session-1".to_owned()),
        );
        let plan = SmartAutoPlan {
            key: AffinityKey::new(
                &signals,
                &SmartAutoHeaders::default(),
                &SmartAutoPolicy::default(),
                "/chat/completions",
            ),
            tier: SmartAutoTier::Balance,
            role: WorkRole::Conversation,
            plan_backed: false,
            turn: 1,
            requested: None,
            model: "alpha/m1".to_owned(),
            effort: None,
            reason: RouteReason::Fresh,
            user_pin: false,
            review: None,
            task: None,
            admits_filtered: false,
            template: SelectionEvent::new(
                SelectionStage::Solver,
                SelectionState::Selected,
                "alpha/m1",
            ),
        };
        let served = ModelId {
            profile: "alpha".to_owned(),
            model: "m1".to_owned(),
            window: None,
        };

        assert!(plan.commit(500, &served).is_none());
        assert!(plan.commit(429, &served).is_none());
        assert_eq!(
            plan.commit(200, &served).map(|commit| commit.model),
            Some("alpha/m1".to_owned())
        );
    }

    #[test]
    fn a_user_pin_commits_only_for_the_directed_model() {
        let signals = TurnSignals::from_body(
            "/chat/completions",
            &serde_json::json!({}),
            0,
            Some("session-1".to_owned()),
        );
        let plan = SmartAutoPlan {
            key: AffinityKey::new(
                &signals,
                &SmartAutoHeaders::default(),
                &SmartAutoPolicy::default(),
                "/chat/completions",
            ),
            tier: SmartAutoTier::Balance,
            role: WorkRole::Conversation,
            plan_backed: false,
            turn: 1,
            requested: None,
            model: "alpha/m1".to_owned(),
            effort: None,
            reason: RouteReason::UserDirective,
            user_pin: true,
            review: None,
            task: None,
            admits_filtered: false,
            template: SelectionEvent::new(
                SelectionStage::Solver,
                SelectionState::Selected,
                "alpha/m1",
            ),
        };
        let directed = ModelId {
            profile: "alpha".to_owned(),
            model: "m1".to_owned(),
            window: None,
        };
        let fallback = ModelId {
            profile: "beta".to_owned(),
            model: "m2".to_owned(),
            window: None,
        };

        assert_eq!(
            plan.commit(200, &directed).map(|commit| commit.user_pin),
            Some(true)
        );
        assert_eq!(
            plan.commit(200, &fallback).map(|commit| commit.user_pin),
            Some(false)
        );
    }

    /// Drives the body stream to exhaustion, returning every chunk as text.
    async fn drain(mut state: StreamState<TestStream>) -> Vec<String> {
        let mut chunks = Vec::new();
        while let Some((item, next)) = pump(state).await {
            chunks.push(String::from_utf8(item.unwrap().to_vec()).unwrap());
            state = next;
        }
        chunks
    }

    fn ping_count(chunks: &[String]) -> usize {
        chunks.iter().filter(|c| *c == SSE_KEEPALIVE_FRAME).count()
    }

    #[tokio::test]
    async fn active_cutoff_closes_an_existing_stream() {
        let upstream = slow_stream(vec![(SILENCE_MS, "data: late\n\n")]);
        let state = state_for(upstream, None, None);
        state.cutoffs.add("test", chrono::Utc::now()).unwrap();
        let (event, state) = pump(state).await.unwrap();
        assert!(
            String::from_utf8(event.unwrap().to_vec())
                .unwrap()
                .contains("cutoff active until removed")
        );
        assert_eq!(state.upstream_end, UpstreamEnd::Cutoff);
    }

    #[tokio::test]
    async fn active_cutoff_closes_a_partial_sse_event_cleanly() {
        let upstream = slow_stream(vec![(SILENCE_MS, "data: late\n\n")]);
        let mut state = state_for(upstream, None, None);
        state.trailing_newlines = 1;
        state.cutoffs.add("test", chrono::Utc::now()).unwrap();
        let (event, _) = pump(state).await.unwrap();
        assert!(
            String::from_utf8(event.unwrap().to_vec())
                .unwrap()
                .starts_with("\n\ndata:")
        );
    }

    #[tokio::test]
    async fn pings_while_the_upstream_is_silent_then_stops_once_bytes_flow() {
        let upstream = slow_stream(vec![(SILENCE_MS, "data: one\n\n"), (0, "data: two\n\n")]);
        let chunks = drain(state_for(upstream, Some(KEEPALIVE), None)).await;

        assert!(ping_count(&chunks) >= 2, "{chunks:?}");
        let payloads: Vec<&String> = chunks
            .iter()
            .filter(|c| *c != SSE_KEEPALIVE_FRAME)
            .collect();
        assert_eq!(payloads, vec!["data: one\n\n", "data: two\n\n"]);
        // The second payload followed the first with no delay, so no ping can
        // separate them.
        let first = chunks.iter().position(|c| c == "data: one\n\n").unwrap();
        assert_eq!(chunks[first + 1], "data: two\n\n", "{chunks:?}");
    }

    #[tokio::test]
    async fn no_ping_lands_inside_an_event_split_across_upstream_chunks() {
        let upstream = slow_stream(vec![
            (0, "data: {\"choices\":[{\"delta\":{\"content\":\"A30 \\\"c"),
            (SILENCE_MS, "\"}}]}\n\n"),
            (SILENCE_MS, "data: [DONE]\r\n\r\n"),
        ]);
        let chunks = drain(state_for(upstream, Some(KEEPALIVE), None)).await;

        let first = chunks
            .iter()
            .position(|c| c.starts_with("data: {"))
            .unwrap();
        assert_eq!(chunks[first + 1], "\"}}]}\n\n", "{chunks:?}");
        let done = chunks
            .iter()
            .position(|c| c.starts_with("data: [DONE]"))
            .unwrap();
        assert!(ping_count(&chunks[first + 1..done]) >= 1, "{chunks:?}");
    }

    #[tokio::test]
    async fn a_pass_through_stream_that_fails_mid_event_ends_with_an_error_event() {
        let refused = reqwest::Client::new()
            .get("http://127.0.0.1:1/")
            .send()
            .await
            .unwrap_err();
        let upstream = stream::iter(vec![
            Ok(Bytes::from_static(b": hi\n\ndata: {\"cho")),
            Err(refused),
        ])
        .boxed();
        let mut state = state_for(upstream, None, None);
        state.transform = Some(BodyTransform::sse(true, NameMap::default()));

        let text = drain(state).await.concat();

        assert!(text.starts_with(": hi\n\n"), "{text}");
        assert!(!text.contains("cho"), "{text}");
        let event = text.trim_start_matches(": hi\n\n");
        assert!(event.starts_with("data: {\"error\""), "{text}");
        assert!(event.contains("upstream stream error"), "{text}");
        assert!(event.ends_with("\n\n"), "{text}");
    }

    #[tokio::test]
    async fn an_error_after_a_disengaged_rewrite_closes_the_open_event_first() {
        let refused = reqwest::Client::new()
            .get("http://127.0.0.1:1/")
            .send()
            .await
            .unwrap_err();
        let upstream =
            stream::iter(vec![Ok(Bytes::from_static(b"data: {\"cho")), Err(refused)]).boxed();
        let mut state = state_for(upstream, None, None);
        state.transform = Some(BodyTransform::sse(false, NameMap::default()));

        let text = drain(state).await.concat();

        assert!(
            text.starts_with("data: {\"cho\n\ndata: {\"error\""),
            "{text}"
        );
    }

    #[test]
    fn trailing_newlines_carry_across_chunks_and_skip_carriage_returns() {
        assert_eq!(trailing_newlines(0, b"data: x\r\n\r\n"), 2);
        assert_eq!(trailing_newlines(1, b"\n"), 2);
        assert_eq!(trailing_newlines(2, b"data: x"), 0);
        assert_eq!(trailing_newlines(2, b""), 2);
        assert_eq!(trailing_newlines(u8::MAX, b"\n"), u8::MAX);
    }

    #[tokio::test]
    async fn client_closing_before_upstream_eof_still_reports_usage_and_ttft() {
        let usage_frame = "data: {\"choices\":[],\"usage\":{\"prompt_tokens\":1200,\"completion_tokens\":34}}\n\ndata: [DONE]\n\n";
        // The upstream never reaches EOF while the client is reading.
        let upstream = stream::iter(vec![Ok(Bytes::from(usage_frame))])
            .chain(stream::pending())
            .boxed();
        let (sender, receiver) = tokio::sync::oneshot::channel();
        let state = state_for(upstream, None, Some(sender));

        let (first, state) = pump(state).await.unwrap();
        assert_eq!(first.unwrap(), Bytes::from(usage_frame));
        drop(state);

        let summary = receiver.await.expect("summary must be sent on drop");
        assert!(summary.ttft_ms.is_some());
        let usage = scrape_usage(&summary.tail);
        assert_eq!((usage.tokens_in, usage.tokens_out), (1200, 34));
    }

    /// A native `/v1/messages` stream reports input and cache usage only in
    /// `message_start`. The final `message_delta` carries output tokens only.
    fn long_native_messages_stream() -> Vec<reqwest::Result<Bytes>> {
        let start = "event: message_start\ndata: {\"type\":\"message_start\",\"message\":{\"id\":\"msg_1\",\"type\":\"message\",\"role\":\"assistant\",\"model\":\"claude-opus\",\"content\":[],\"usage\":{\"input_tokens\":12,\"cache_creation_input_tokens\":30,\"cache_read_input_tokens\":900,\"output_tokens\":1}}}\n\n";
        let delta = "event: content_block_delta\ndata: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"text_delta\",\"text\":\"lorem ipsum dolor sit amet \"}}\n\n";
        let end = "event: message_delta\ndata: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"end_turn\"},\"usage\":{\"output_tokens\":4000}}\n\nevent: message_stop\ndata: {\"type\":\"message_stop\"}\n\n";
        let delta_count = USAGE_SCRAPE_TAIL_BYTES / delta.len() + 1;
        std::iter::once(start)
            .chain(std::iter::repeat_n(delta, delta_count))
            .chain(std::iter::once(end))
            .map(|frame| Ok(Bytes::from_static(frame.as_bytes())))
            .collect()
    }

    #[tokio::test]
    async fn long_native_messages_stream_keeps_message_start_cache_usage() {
        let (sender, receiver) = tokio::sync::oneshot::channel::<StreamSummary>();
        let upstream = stream::iter(long_native_messages_stream()).boxed();

        drain(state_for(upstream, None, Some(sender))).await;
        let usage = summary_usage(&receiver.await.unwrap());

        assert_eq!(
            usage,
            ScrapedUsage {
                tokens_in: 12,
                tokens_out: 4000,
                cache_read_tokens: 900,
                cache_write_tokens: 30,
            }
        );
    }

    #[test]
    fn no_eligible_model_names_every_restriction() {
        let selector = HubSelector::parse("hub/smart-auto-fast", &BTreeMap::new())
            .unwrap()
            .unwrap();
        let policy = SmartAutoPolicy {
            include: vec![BTreeSet::from([
                "alpha/*".to_string(),
                "beta/*".to_string(),
            ])],
            exclude: BTreeSet::from(["*preview*".to_string()]),
            min_context_tokens: Some(1_000_000),
            ..SmartAutoPolicy::default()
        };
        let profiles = ProfileFilter::from_list("beta,gamma");

        let error = no_eligible_model(&selector, &policy, Some(&profiles), "/v1/messages", false);

        let AppError::BadRequest(message) = error else {
            panic!("expected a 400, got {error:?}");
        };
        assert_eq!(
            message,
            "smart_auto_no_eligible_model: no model serves hub/smart-auto-fast on /v1/messages \
             under: tier fast, profiles beta|gamma, include alpha/*|beta/*, exclude *preview*, \
             min context 1000000 tokens"
        );
    }

    #[test]
    fn no_eligible_model_names_an_image_request() {
        let selector = HubSelector::parse("hub/smart-auto", &BTreeMap::new())
            .unwrap()
            .unwrap();

        let error = no_eligible_model(
            &selector,
            &SmartAutoPolicy::default(),
            None,
            "/v1/messages",
            true,
        );

        let AppError::BadRequest(message) = error else {
            panic!("expected a 400, got {error:?}");
        };
        assert_eq!(
            message,
            "smart_auto_no_eligible_model: no model serves hub/smart-auto on /v1/messages \
             under: tier balance, image input"
        );
    }

    #[test]
    fn routed_by_label_names_who_chose_the_model() {
        assert_eq!(routed_by_label(true, None), "copilot-auto");
        assert_eq!(
            routed_by_label(false, Some(SmartAutoTier::Balance)),
            "smart-auto:balance"
        );
        assert_eq!(
            routed_by_label(false, Some(SmartAutoTier::Intelligence)),
            "smart-auto:intelligence"
        );
        assert_eq!(routed_by_label(false, None), "pinned");
    }

    #[test]
    fn profile_filter_restricts_the_pool_only_when_it_names_a_concrete_profile() {
        let filter = |value: &str| {
            let mut headers = HeaderMap::new();
            headers.insert(ProfileFilter::HEADER, value.parse().unwrap());
            concrete_profile_filter(&headers).map(|filter| filter.to_list())
        };

        assert_eq!(filter("hub"), None);
        assert_eq!(filter(" "), None);
        assert_eq!(filter("hub, Beta"), Some("hub,beta".to_string()));
        assert_eq!(concrete_profile_filter(&HeaderMap::new()), None);
    }

    #[test]
    fn error_reason_reads_a_gzip_error_body() {
        use std::io::Write;
        let mut enc = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
        enc.write_all(br#"{"error":{"message":"quota exceeded for this key"}}"#)
            .unwrap();
        assert_eq!(
            error_reason(429, &enc.finish().unwrap()),
            "quota exceeded for this key"
        );
    }

    #[test]
    fn warning_reset_uses_the_provider_hint_only_for_limit_failures() {
        let response = axum::http::Response::builder()
            .status(429)
            .header("retry-after", "20")
            .body(Vec::<u8>::new())
            .unwrap();
        let now = now_ms();
        let hint = reset_hint(&response.into()).unwrap();
        assert!(hint >= now + 20_000 && hint <= now_ms() + 20_000);
        let mut outcome = RequestOutcome {
            status: 429,
            error: Some("rate limited".into()),
            ..Default::default()
        };
        assert_eq!(warning_reset(&outcome, Some(hint), b""), Some(hint));
        let body = br#"{"error":{"reset_at_ms":1800000000123}}"#;
        assert_eq!(warning_reset(&outcome, None, body), Some(1_800_000_000_123));
        outcome.status = 401;
        assert_eq!(warning_reset(&outcome, Some(hint), body), None);
    }

    #[test]
    fn error_reason_prefers_the_json_message() {
        let model = br#"{"error":{"message":"not found","code":"model_not_found"}}"#;
        assert_eq!(error_reason(404, model), "Invalid model: not found");
        let wrapped = br#"{"error":{"message":"retry later","status":429}}"#;
        let reason = error_reason(502, wrapped);
        assert_eq!(
            apm::Outcome::from_response(502, Some(&reason)),
            apm::Outcome::Quota
        );
        let body = br#"{"error":{"code":400,"message":"request (69657 tokens) exceeds the available context size (65536 tokens)","type":"exceed_context_size_error"}}"#;
        assert_eq!(
            error_reason(400, body),
            "request (69657 tokens) exceeds the available context size (65536 tokens)"
        );
        assert_eq!(error_reason(400, br#"{"error":"bad model"}"#), "bad model");
        assert_eq!(
            error_reason(500, b"  upstream exploded \n"),
            "upstream exploded"
        );
        assert_eq!(
            error_reason(404, b""),
            "HTTP 404 with empty body from upstream"
        );
        assert_eq!(
            error_reason(400, "x".repeat(2000).as_bytes()).len(),
            ERROR_REASON_MAX_CHARS
        );
    }

    fn with_watchdog(
        mut state: StreamState<TestStream>,
        idle: Duration,
    ) -> StreamState<TestStream> {
        state.watchdog = Some(StreamWatchdog::new(None, idle));
        state.last_upstream = Instant::now();
        state
    }

    #[tokio::test]
    async fn a_silence_shorter_than_the_idle_timeout_only_pings() {
        let upstream = slow_stream(vec![
            (0, "data: first\n\n"),
            (SILENCE_MS, "data: second\n\n"),
        ]);
        let state = with_watchdog(
            state_for(upstream, Some(KEEPALIVE), None),
            Duration::from_millis(SILENCE_MS * 20),
        );
        let chunks = drain(state).await;
        assert!(ping_count(&chunks) >= 2, "{chunks:?}");
        assert!(
            chunks.contains(&"data: second\n\n".to_owned()),
            "{chunks:?}"
        );
        assert!(!chunks.iter().any(|c| c.contains("stalled")), "{chunks:?}");
    }

    #[tokio::test]
    async fn a_silence_longer_than_the_idle_timeout_stalls_however_often_it_pings() {
        let upstream = slow_stream(vec![
            (0, "data: first\n\n"),
            (SILENCE_MS * 20, "data: late\n\n"),
        ]);
        let state = with_watchdog(
            state_for(upstream, Some(KEEPALIVE), None),
            Duration::from_millis(SILENCE_MS),
        );
        let chunks = drain(state).await;
        assert!(chunks.iter().any(|c| c.contains("stalled")), "{chunks:?}");
        assert!(!chunks.contains(&"data: late\n\n".to_owned()), "{chunks:?}");
    }

    #[tokio::test]
    async fn no_ping_after_the_stream_ends() {
        let upstream = slow_stream(vec![(0, "data: only\n\n")]);
        let chunks = drain(state_for(upstream, Some(KEEPALIVE), None)).await;
        assert_eq!(chunks, vec!["data: only\n\n"]);
    }

    #[tokio::test]
    async fn a_disabled_keepalive_never_pings_however_long_the_silence() {
        let upstream = slow_stream(vec![(SILENCE_MS, "data: one\n\n")]);
        let chunks = drain(state_for(upstream, None, None)).await;
        assert_eq!(chunks, vec!["data: one\n\n"]);
    }

    #[tokio::test]
    async fn ping_bytes_reach_the_client_but_not_the_stats() {
        let (sender, receiver) = tokio::sync::oneshot::channel::<StreamSummary>();
        let upstream = slow_stream(vec![(SILENCE_MS, "data: real\n\n")]);
        let chunks = drain(state_for(upstream, Some(KEEPALIVE), Some(sender))).await;
        assert!(ping_count(&chunks) >= 2, "{chunks:?}");

        let summary = receiver.await.unwrap();
        assert_eq!(String::from_utf8(summary.tail).unwrap(), "data: real\n\n");
        // The clock starts at the real first byte, not at the first ping.
        let ttft = summary.ttft_ms.unwrap();
        assert!(ttft >= SILENCE_MS, "ttft {ttft}ms measured from a ping");
    }

    #[tokio::test]
    async fn a_drained_stream_reports_a_complete_upstream_and_the_bytes_sent() {
        let (sender, receiver) = tokio::sync::oneshot::channel::<StreamSummary>();
        let upstream = stream::iter(vec![Ok(Bytes::from_static(b"data: one\n\n"))]).boxed();

        drain(state_for(upstream, None, Some(sender))).await;
        let summary = receiver.await.unwrap();

        assert_eq!(summary.upstream_end, UpstreamEnd::Complete);
        assert_eq!(summary.bytes_sent, "data: one\n\n".len() as u64);
    }

    #[tokio::test]
    async fn a_stream_dropped_mid_body_reports_an_open_upstream_and_the_bytes_sent() {
        let (sender, receiver) = tokio::sync::oneshot::channel::<StreamSummary>();
        let upstream = stream::iter(vec![
            Ok(Bytes::from_static(b"data: one\n\n")),
            Ok(Bytes::from_static(b"data: two\n\n")),
        ])
        .boxed();
        let (first, state) = pump(state_for(upstream, None, Some(sender))).await.unwrap();
        assert_eq!(first.unwrap(), "data: one\n\n");

        drop(state);
        let summary = receiver.await.unwrap();

        assert_eq!(summary.upstream_end, UpstreamEnd::Open);
        assert_eq!(summary.bytes_sent, "data: one\n\n".len() as u64);
    }

    fn two_upstream_state(first: &str, second: &str) -> (AppState, tempfile::TempDir) {
        let config = HubConfig::from_map(&HashMap::from([
            ("LLM_HUB_PROFILES".into(), "one,two".into()),
            ("LLM_HUB_ONE_BASE_URL".into(), format!("{first}/v1")),
            ("LLM_HUB_TWO_BASE_URL".into(), format!("{second}/v1")),
        ]))
        .unwrap();
        let dir = tempfile::tempdir().unwrap();
        let state = AppState::with_runtime(
            config,
            None,
            Arc::new(crate::services::memory_credential_store::MemoryCredentialStore::default()),
            Arc::new(crate::services::fake_gh_cli::FakeGhCli::new(
                crate::services::gh_cli::GhOutcome::Token("gho_test".into()),
            )),
            crate::HubRuntime::in_dir(dir.path(), HashMap::new()),
        )
        .unwrap();
        (state, dir)
    }

    async fn ask_for_tokens(state: &AppState, fallbacks: &'static str) -> StatusCode {
        let mut headers = HeaderMap::new();
        headers.insert(
            crate::consts::HEADER_FALLBACKS,
            HeaderValue::from_static(fallbacks),
        );
        let body = Bytes::from_static(
            br#"{"model":"one/m","max_tokens":32000,"messages":[{"role":"user","content":"hi"}]}"#,
        );
        let response = attempt_loop(
            state,
            Method::POST,
            "/v1/chat/completions",
            &headers,
            body,
            RouteKind::OpenAi,
        )
        .await
        .unwrap();
        let status = response.status();
        let _ = axum::body::to_bytes(response.into_body(), usize::MAX).await;
        status
    }

    fn token_error(message: &str) -> wiremock::ResponseTemplate {
        wiremock::ResponseTemplate::new(400).set_body_json(serde_json::json!({
            "error": {"message": message, "type": "invalid_request_error"}
        }))
    }

    fn chat_ok() -> wiremock::ResponseTemplate {
        wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "choices": [{"message": {"role": "assistant", "content": "ok"}}],
            "usage": {"prompt_tokens": 1, "completion_tokens": 1}
        }))
    }

    #[test]
    fn free_agent_selectors_admit_only_free_task_capable_models() {
        use crate::schemas::model_descriptor::ModelDescriptor;
        let vars = HashMap::from([
            (
                "LLM_HUB_PROFILES".to_string(),
                "groq,gemini,paid".to_string(),
            ),
            (
                "LLM_HUB_GROQ_BASE_URL".into(),
                "http://127.0.0.1:9/v1".into(),
            ),
            ("LLM_HUB_GROQ_PROVIDER".into(), "groq".into()),
            ("LLM_HUB_GROQ_API_KEY".into(), "k".into()),
            ("LLM_HUB_GROQ_DATA_POLICY".into(), "no-train".into()),
            (
                "LLM_HUB_GEMINI_BASE_URL".into(),
                "http://127.0.0.1:9/v1".into(),
            ),
            ("LLM_HUB_GEMINI_PROVIDER".into(), "gemini".into()),
            ("LLM_HUB_GEMINI_API_KEY".into(), "k".into()),
            ("LLM_HUB_GEMINI_DATA_POLICY".into(), "may-train".into()),
            (
                "LLM_HUB_PAID_BASE_URL".into(),
                "http://127.0.0.1:9/v1".into(),
            ),
            ("LLM_HUB_PAID_API_KEY".into(), "k".into()),
        ]);
        let config = HubConfig::from_map(&vars).unwrap();
        let open = HubSelector::parse("hub/free-agent", &std::collections::BTreeMap::default())
            .unwrap()
            .unwrap();
        let private = HubSelector::parse(
            "hub/free-agent-private",
            &std::collections::BTreeMap::default(),
        )
        .unwrap()
        .unwrap();
        let plain = HubSelector::parse("hub/smart-auto", &std::collections::BTreeMap::default())
            .unwrap()
            .unwrap();
        let groq = ModelDescriptor::for_test("groq/llama-3.3-70b");
        let gemini = ModelDescriptor::for_test("gemini/gemini-2.5-flash");
        let paid = ModelDescriptor::for_test("paid/big");
        let no_tools = ModelDescriptor {
            tool_support: Some(false),
            ..ModelDescriptor::for_test("groq/x")
        };

        assert!(free_agent_admits(&config, &open, &groq));
        assert!(free_agent_admits(&config, &open, &gemini));
        assert!(!free_agent_admits(&config, &open, &paid));
        assert!(!free_agent_admits(&config, &open, &no_tools));
        assert!(free_agent_admits(&config, &private, &groq));
        assert!(!free_agent_admits(&config, &private, &gemini));
        assert!(free_agent_admits(&config, &plain, &paid));
    }

    #[test]
    fn free_group_skips_a_provider_with_no_key_and_a_model_a_worker_cannot_use() {
        use crate::schemas::model_descriptor::ModelDescriptor;
        let config = HubConfig::from_map(&HashMap::from([
            ("LLM_HUB_PROFILES".into(), "keyed,bare".into()),
            (
                "LLM_HUB_KEYED_BASE_URL".into(),
                "http://127.0.0.1:9/v1".into(),
            ),
            ("LLM_HUB_KEYED_PROVIDER".into(), "groq".into()),
            ("LLM_HUB_KEYED_API_KEY".into(), "k".into()),
            (
                "LLM_HUB_BARE_BASE_URL".into(),
                "http://127.0.0.1:9/v1".into(),
            ),
            ("LLM_HUB_BARE_PROVIDER".into(), "openrouter-free".into()),
        ]))
        .unwrap();
        let dir = tempfile::tempdir().unwrap();
        let state = AppState::new_in(
            config.clone(),
            None,
            crate::HubRuntime::in_dir(dir.path(), HashMap::new()),
        )
        .unwrap();
        state.set_model_descriptors(vec![
            ModelDescriptor::for_test("bare/free-model"),
            ModelDescriptor::for_test("keyed/whisper-large"),
            ModelDescriptor::for_test("keyed/coder"),
        ]);

        let Ok(HubResolution::Resolved { primary, fallbacks }) = resolve_free_group(
            &state,
            &config,
            &ModelId::parse("free/auto").unwrap(),
            vec![],
        ) else {
            panic!("free/auto did not resolve");
        };

        assert_eq!(primary.qualified(), "keyed/coder");
        assert!(fallbacks.is_empty());
    }

    fn keyed_free_state(
        ids: &[&str],
        rules: Option<&str>,
    ) -> (HubConfig, AppState, tempfile::TempDir) {
        let config = HubConfig::from_map(&HashMap::from([
            ("LLM_HUB_PROFILES".into(), "keyed".into()),
            (
                "LLM_HUB_KEYED_BASE_URL".into(),
                "http://127.0.0.1:9/v1".into(),
            ),
            ("LLM_HUB_KEYED_PROVIDER".into(), "groq".into()),
            ("LLM_HUB_KEYED_API_KEY".into(), "k".into()),
        ]))
        .unwrap();
        let dir = tempfile::tempdir().unwrap();
        let state = AppState::new_in(
            config.clone(),
            None,
            crate::HubRuntime::in_dir(dir.path(), HashMap::new()),
        )
        .unwrap();
        state.set_model_descriptors(ids.iter().map(|id| ModelDescriptor::for_test(id)).collect());
        if let Some(rules) = rules {
            state.smart_auto_rules().replace(rules.as_bytes()).unwrap();
        }
        (config, state, dir)
    }

    fn free_auto_chain(config: &HubConfig, state: &AppState) -> Vec<String> {
        let Ok(HubResolution::Resolved { primary, fallbacks }) =
            resolve_free_group(state, config, &ModelId::parse("free/auto").unwrap(), vec![])
        else {
            panic!("free/auto did not resolve");
        };
        std::iter::once(primary.qualified())
            .chain(fallbacks)
            .collect()
    }

    #[test]
    fn free_auto_drops_a_model_smart_auto_denies() {
        let (config, state, _dir) = keyed_free_state(
            &["keyed/good-model", "keyed/subq-savant-1.4-free"],
            Some(r#"{"exclude":["keyed/subq-*"]}"#),
        );

        assert_eq!(free_auto_chain(&config, &state), ["keyed/good-model"]);
    }

    #[test]
    fn free_auto_ranks_by_smart_auto_quality_before_provider_order() {
        let strong = "keyed/claude-opus-4-5";
        let weak = "keyed/aaa-unknown-model";
        assert!(
            SmartAutoSuitability::quality_pct(strong, None)
                > SmartAutoSuitability::quality_pct(weak, None)
        );
        let (config, state, _dir) = keyed_free_state(&[weak, strong], None);

        assert_eq!(free_auto_chain(&config, &state), [strong, weak]);
    }

    #[test]
    fn free_auto_keeps_the_unfiltered_order_when_the_filter_empties_it() {
        let (config, state, _dir) =
            keyed_free_state(&["keyed/only-model"], Some(r#"{"exclude":["keyed/*"]}"#));

        assert_eq!(free_auto_chain(&config, &state), ["keyed/only-model"]);
    }

    fn gemini_and_groq_state() -> (HubConfig, AppState, tempfile::TempDir) {
        let vars = HashMap::from([
            ("LLM_HUB_PROFILES".to_string(), "groq,gemini".to_string()),
            (
                "LLM_HUB_GROQ_BASE_URL".into(),
                "http://127.0.0.1:9/v1".into(),
            ),
            ("LLM_HUB_GROQ_PROVIDER".into(), "groq".into()),
            ("LLM_HUB_GROQ_API_KEY".into(), "k".into()),
            ("LLM_HUB_GROQ_DATA_POLICY".into(), "no-train".into()),
            (
                "LLM_HUB_GEMINI_BASE_URL".into(),
                "http://127.0.0.1:9/v1".into(),
            ),
            ("LLM_HUB_GEMINI_PROVIDER".into(), "gemini".into()),
            ("LLM_HUB_GEMINI_API_KEY".into(), "k".into()),
            ("LLM_HUB_GEMINI_DATA_POLICY".into(), "may-train".into()),
            ("LLM_HUB_GEMINI_MODELS".into(), "*gemini-*".into()),
        ]);
        let config = HubConfig::from_map(&vars).unwrap();
        let dir = tempfile::tempdir().unwrap();
        let state = AppState::new_in(
            config.clone(),
            None,
            crate::HubRuntime::in_dir(dir.path(), HashMap::new()),
        )
        .unwrap();
        state.set_model_descriptors(vec![
            crate::schemas::model_descriptor::ModelDescriptor::for_test("groq/llama-3.3-70b"),
            crate::schemas::model_descriptor::ModelDescriptor::for_test(
                "gemini/models/gemini-2.5-flash",
            ),
            crate::schemas::model_descriptor::ModelDescriptor::for_test(
                "gemini/models/gemini-embedding-001",
            ),
            crate::schemas::model_descriptor::ModelDescriptor::for_test("gemini/models/text-bison"),
        ]);
        (config, state, dir)
    }

    #[test]
    fn free_auto_ranks_the_higher_quality_model_first_across_providers() {
        let (config, state, _dir) = gemini_and_groq_state();

        let Ok(HubResolution::Resolved { primary, fallbacks }) = resolve_free_group(
            &state,
            &config,
            &ModelId::parse("free/auto").unwrap(),
            vec![],
        ) else {
            panic!("free/auto did not resolve");
        };

        assert_eq!(primary.qualified(), "groq/llama-3.3-70b");
        assert_eq!(
            fallbacks,
            vec!["gemini/models/gemini-2.5-flash".to_string()]
        );
    }

    #[test]
    fn free_private_never_routes_to_gemini_because_it_may_train() {
        let (config, state, _dir) = gemini_and_groq_state();

        let Ok(HubResolution::Resolved { primary, fallbacks }) = resolve_free_group(
            &state,
            &config,
            &ModelId::parse("free/private").unwrap(),
            vec![],
        ) else {
            panic!("free/private did not resolve");
        };

        assert_eq!(primary.qualified(), "groq/llama-3.3-70b");
        assert!(fallbacks.is_empty());
    }

    fn resolve_auto(config: &HubConfig, state: &AppState) -> (String, Vec<String>) {
        let Ok(HubResolution::Resolved { primary, fallbacks }) =
            resolve_free_group(state, config, &ModelId::parse("free/auto").unwrap(), vec![])
        else {
            panic!("free/auto did not resolve");
        };
        (primary.qualified(), fallbacks)
    }

    fn record(state: &AppState, id: &str, probe_state: crate::services::model_probe::ProbeState) {
        use crate::services::model_probe::ProbeEntry;
        let entry = ProbeEntry::after(
            None,
            probe_state,
            5,
            Some(true),
            "",
            crate::services::store::now_ms(),
        );
        state.model_probes().record(id, entry);
    }

    #[test]
    fn free_auto_never_routes_to_a_model_the_probe_found_unusable() {
        use crate::services::model_probe::ProbeState;
        let (config, state, _dir) = gemini_and_groq_state();
        record(
            &state,
            "gemini/models/gemini-2.5-flash",
            ProbeState::NotEntitled,
        );

        let (primary, fallbacks) = resolve_auto(&config, &state);

        assert_eq!(primary, "groq/llama-3.3-70b");
        assert!(fallbacks.is_empty());
    }

    #[test]
    fn free_private_and_auto_skip_every_unusable_state_and_serve_only_probed_models() {
        use crate::services::model_probe::ProbeState;
        for bad in [
            ProbeState::NotEntitled,
            ProbeState::Auth,
            ProbeState::Balance,
        ] {
            let (config, state, _dir) = gemini_and_groq_state();
            record(&state, "groq/llama-3.3-70b", bad);
            let none = resolve_free_group(
                &state,
                &config,
                &ModelId::parse("free/private").unwrap(),
                vec![],
            );
            assert!(matches!(
                none,
                Err(AppError::Rejected(StatusCode::SERVICE_UNAVAILABLE, _))
            ));
            let (primary, fallbacks) = resolve_auto(&config, &state);
            assert_eq!(primary, "gemini/models/gemini-2.5-flash");
            assert!(fallbacks.is_empty());
        }
        let (config, state, _dir) = gemini_and_groq_state();
        record(&state, "groq/llama-3.3-70b", ProbeState::Works);
        let Ok(HubResolution::Resolved { primary, .. }) = resolve_free_group(
            &state,
            &config,
            &ModelId::parse("free/private").unwrap(),
            vec![],
        ) else {
            panic!("free/private did not resolve");
        };
        assert_eq!(primary.qualified(), "groq/llama-3.3-70b");
    }

    #[test]
    fn free_auto_puts_a_verified_model_before_an_unprobed_one_of_a_better_provider() {
        use crate::services::model_probe::ProbeState;
        let (config, state, _dir) = gemini_and_groq_state();
        record(&state, "groq/llama-3.3-70b", ProbeState::Works);

        let (primary, fallbacks) = resolve_auto(&config, &state);

        assert_eq!(primary, "groq/llama-3.3-70b");
        assert_eq!(
            fallbacks,
            vec!["gemini/models/gemini-2.5-flash".to_string()]
        );
    }

    #[test]
    fn free_auto_ranks_a_model_without_tool_calls_last_and_has_no_route_when_all_are_unusable() {
        use crate::services::model_probe::{ProbeEntry, ProbeState};
        let (config, state, _dir) = gemini_and_groq_state();
        let now = crate::services::store::now_ms();
        state.model_probes().record(
            "gemini/models/gemini-2.5-flash",
            ProbeEntry::after(None, ProbeState::Works, 5, Some(false), "", now),
        );
        let (primary, fallbacks) = resolve_auto(&config, &state);
        assert_eq!(primary, "groq/llama-3.3-70b");
        assert_eq!(
            fallbacks,
            vec!["gemini/models/gemini-2.5-flash".to_string()]
        );

        record(&state, "groq/llama-3.3-70b", ProbeState::Balance);
        record(&state, "gemini/models/gemini-2.5-flash", ProbeState::Auth);
        let none = resolve_free_group(
            &state,
            &config,
            &ModelId::parse("free/auto").unwrap(),
            vec![],
        );
        assert!(matches!(
            none,
            Err(AppError::Rejected(StatusCode::SERVICE_UNAVAILABLE, _))
        ));
    }

    #[tokio::test]
    async fn a_refused_message_field_is_dropped_and_the_request_sent_again() {
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, MockServer, Request, Respond, ResponseTemplate};

        struct ByField;
        impl Respond for ByField {
            fn respond(&self, request: &Request) -> ResponseTemplate {
                if String::from_utf8_lossy(&request.body).contains("reasoning_details") {
                    token_error("'messages.1' : property 'reasoning_details' is unsupported")
                } else {
                    chat_ok()
                }
            }
        }
        let one = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/v1/chat/completions"))
            .respond_with(ByField)
            .mount(&one)
            .await;
        let (state, _dir) = two_upstream_state(&one.uri(), "http://127.0.0.1:9");
        let body = Bytes::from_static(
            br#"{"model":"one/m","messages":[{"role":"user","content":"a"},{"role":"assistant","content":"b","reasoning_details":[1]},{"role":"user","content":"c"}]}"#,
        );

        for _ in 0..2 {
            let response = attempt_loop(
                &state,
                Method::POST,
                "/v1/chat/completions",
                &HeaderMap::new(),
                body.clone(),
                RouteKind::OpenAi,
            )
            .await
            .unwrap();
            assert_eq!(response.status(), StatusCode::OK);
            let _ = axum::body::to_bytes(response.into_body(), usize::MAX).await;
        }

        // First call: rejected then resent. Second call: stripped before the first send.
        assert_eq!(one.received_requests().await.unwrap().len(), 3);
        assert_eq!(
            state.message_fields().learned("one", "m"),
            vec!["reasoning_details"]
        );
    }

    #[tokio::test]
    async fn a_sign_in_401_in_a_free_or_hub_chain_falls_to_the_next_model_and_cools_the_first() {
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let closed = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/v1/chat/completions"))
            .respond_with(ResponseTemplate::new(401).set_body_json(serde_json::json!({
                "error": {"message": "You need to sign in to use this model"}
            })))
            .mount(&closed)
            .await;
        let good = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/v1/chat/completions"))
            .respond_with(chat_ok())
            .mount(&good)
            .await;
        let config = HubConfig::from_map(&HashMap::from([
            ("LLM_HUB_PROFILES".into(), "kilo,grq".into()),
            (
                "LLM_HUB_KILO_BASE_URL".into(),
                format!("{}/v1", closed.uri()),
            ),
            ("LLM_HUB_KILO_PROVIDER".into(), "gemini".into()),
            ("LLM_HUB_KILO_API_KEY".into(), "k".into()),
            ("LLM_HUB_GRQ_BASE_URL".into(), format!("{}/v1", good.uri())),
            ("LLM_HUB_GRQ_PROVIDER".into(), "groq".into()),
            ("LLM_HUB_GRQ_API_KEY".into(), "k".into()),
        ]))
        .unwrap();
        let dir = tempfile::tempdir().unwrap();
        let state = AppState::new_in(
            config,
            None,
            crate::HubRuntime::in_dir(dir.path(), HashMap::new()),
        )
        .unwrap();
        state.set_model_descriptors(vec![
            ModelDescriptor::for_test("kilo/m"),
            ModelDescriptor::for_test("grq/m"),
        ]);
        let body = Bytes::from_static(
            br#"{"model":"free/auto","messages":[{"role":"user","content":"hi"}]}"#,
        );
        let response = attempt_loop(
            &state,
            Method::POST,
            "/v1/chat/completions",
            &HeaderMap::new(),
            body,
            RouteKind::OpenAi,
        )
        .await
        .unwrap();

        assert_eq!(response.status(), StatusCode::OK);
        assert!(!good.received_requests().await.unwrap().is_empty());
        let view = state
            .model_health()
            .view("/v1/chat/completions", Instant::now());
        assert!(!closed.received_requests().await.unwrap().is_empty());
        assert!(view.cooled.contains("kilo/m"), "{:?}", view.cooled);
    }

    #[tokio::test]
    async fn a_429_in_a_free_or_hub_chain_falls_to_the_next_model_and_cools_the_first() {
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let quota = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/v1/chat/completions"))
            .respond_with(ResponseTemplate::new(429).set_body_json(serde_json::json!({
                "error": {"code": 429, "message": "You exceeded your current quota, please check your plan and billing details."}
            })))
            .mount(&quota)
            .await;
        let good = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/v1/chat/completions"))
            .respond_with(chat_ok())
            .mount(&good)
            .await;
        let config = HubConfig::from_map(&HashMap::from([
            ("LLM_HUB_PROFILES".into(), "gem,grq".into()),
            ("LLM_HUB_GEM_BASE_URL".into(), format!("{}/v1", quota.uri())),
            ("LLM_HUB_GEM_PROVIDER".into(), "gemini".into()),
            ("LLM_HUB_GEM_API_KEY".into(), "k".into()),
            ("LLM_HUB_GRQ_BASE_URL".into(), format!("{}/v1", good.uri())),
            ("LLM_HUB_GRQ_PROVIDER".into(), "groq".into()),
            ("LLM_HUB_GRQ_API_KEY".into(), "k".into()),
        ]))
        .unwrap();
        let dir = tempfile::tempdir().unwrap();
        let state = AppState::new_in(
            config,
            None,
            crate::HubRuntime::in_dir(dir.path(), HashMap::new()),
        )
        .unwrap();
        state.set_model_descriptors(vec![
            ModelDescriptor::for_test("gem/m"),
            ModelDescriptor::for_test("grq/m"),
        ]);
        // A Retry-On override that omits 429 must not hand the 429 to the client.
        let mut headers = HeaderMap::new();
        headers.insert(
            crate::consts::HEADER_RETRY_ON,
            HeaderValue::from_static("503"),
        );

        for model in ["free/auto", "free/private"] {
            quota.reset().await;
            Mock::given(method("POST"))
                .and(path("/v1/chat/completions"))
                .respond_with(ResponseTemplate::new(429).set_body_json(serde_json::json!({
                    "error": {"code": 429, "message": "You exceeded your current quota"}
                })))
                .mount(&quota)
                .await;
            let body = Bytes::from(format!(
                r#"{{"model":"{model}","messages":[{{"role":"user","content":"hi"}}]}}"#
            ));
            let response = attempt_loop(
                &state,
                Method::POST,
                "/v1/chat/completions",
                &headers,
                body,
                RouteKind::OpenAi,
            )
            .await;
            // free/private needs a no-train profile: neither qualifies, so only free/auto serves.
            if model == "free/auto" {
                let response = response.unwrap();
                assert_eq!(response.status(), StatusCode::OK, "{model}");
                assert!(!good.received_requests().await.unwrap().is_empty());
            } else {
                assert!(response.is_err());
            }
        }
    }

    #[tokio::test]
    async fn a_token_limit_400_is_retried_once_under_the_limit_it_names() {
        use wiremock::matchers::{body_partial_json, method, path};
        use wiremock::{Mock, MockServer};

        let one = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/v1/chat/completions"))
            .and(body_partial_json(serde_json::json!({"max_tokens": 24000})))
            .respond_with(chat_ok())
            .mount(&one)
            .await;
        Mock::given(method("POST"))
            .and(path("/v1/chat/completions"))
            .respond_with(token_error(
                "max_completion_tokens=32000 cannot be greater than max_model_len=24000",
            ))
            .mount(&one)
            .await;
        let (state, _dir) = two_upstream_state(&one.uri(), "http://127.0.0.1:9");

        assert_eq!(ask_for_tokens(&state, "").await, StatusCode::OK);

        assert_eq!(one.received_requests().await.unwrap().len(), 2);
        let report = state.output_caps().report();
        assert_eq!(report["retried"], 1);
        assert_eq!(report["learned"]["one/m"], 24000);
    }

    #[tokio::test]
    async fn a_learned_cap_lowers_the_next_request_before_it_is_sent() {
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, MockServer};

        let one = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/v1/chat/completions"))
            .respond_with(chat_ok())
            .mount(&one)
            .await;
        let (state, _dir) = two_upstream_state(&one.uri(), "http://127.0.0.1:9");
        state.output_caps().learn("one", "m", 16384);

        assert_eq!(ask_for_tokens(&state, "").await, StatusCode::OK);

        let sent: serde_json::Value =
            serde_json::from_slice(&one.received_requests().await.unwrap()[0].body).unwrap();
        assert_eq!(sent["max_tokens"], 16384);
        assert_eq!(state.output_caps().report()["clamped"], 1);
    }

    #[tokio::test]
    async fn a_context_length_400_falls_back_to_the_next_model() {
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, MockServer};

        let one = MockServer::start().await;
        let two = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/v1/chat/completions"))
            .respond_with(token_error("context_length_exceeded"))
            .mount(&one)
            .await;
        Mock::given(method("POST"))
            .and(path("/v1/chat/completions"))
            .respond_with(chat_ok())
            .mount(&two)
            .await;
        let (state, _dir) = two_upstream_state(&one.uri(), &two.uri());

        assert_eq!(ask_for_tokens(&state, "two/m").await, StatusCode::OK);

        assert_eq!(one.received_requests().await.unwrap().len(), 1);
        assert_eq!(two.received_requests().await.unwrap().len(), 1);
        assert_eq!(state.output_caps().report()["fell_back"], 1);
    }

    #[tokio::test]
    async fn an_unrelated_400_is_not_retried() {
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, MockServer};

        let one = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/v1/chat/completions"))
            .respond_with(token_error("invalid api key"))
            .mount(&one)
            .await;
        let (state, _dir) = two_upstream_state(&one.uri(), "http://127.0.0.1:9");

        assert_eq!(ask_for_tokens(&state, "").await, StatusCode::BAD_REQUEST);

        assert_eq!(one.received_requests().await.unwrap().len(), 1);
        assert_eq!(state.output_caps().report()["retried"], 0);
    }

    #[tokio::test]
    async fn no_train_request_skips_may_train_primary_and_records_fallback_provider() {
        use serde_json::json;
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let train = MockServer::start().await;
        let private = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/v1/chat/completions"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "choices": [{"message": {"role": "assistant", "content": "ok"}}],
                "usage": {"prompt_tokens": 1, "completion_tokens": 1}
            })))
            .mount(&private)
            .await;
        let config = HubConfig::from_map(&HashMap::from([
            ("LLM_HUB_PROFILES".into(), "train,private".into()),
            (
                "LLM_HUB_TRAIN_BASE_URL".into(),
                format!("{}/v1", train.uri()),
            ),
            ("LLM_HUB_TRAIN_PROVIDER".into(), "cerebras".into()),
            ("LLM_HUB_TRAIN_DATA_POLICY".into(), "may-train".into()),
            (
                "LLM_HUB_PRIVATE_BASE_URL".into(),
                format!("{}/v1", private.uri()),
            ),
            ("LLM_HUB_PRIVATE_PROVIDER".into(), "zen".into()),
            ("LLM_HUB_PRIVATE_DATA_POLICY".into(), "no-train".into()),
        ]))
        .unwrap();
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open("sqlite", dir.path().join("stats.db").to_str()).unwrap();
        let state = AppState::with_runtime(
            config,
            Some(store),
            Arc::new(crate::services::memory_credential_store::MemoryCredentialStore::default()),
            Arc::new(crate::services::fake_gh_cli::FakeGhCli::new(
                crate::services::gh_cli::GhOutcome::Token("gho_test".into()),
            )),
            crate::HubRuntime::in_dir(dir.path(), HashMap::new()),
        )
        .unwrap();
        let mut live = state.live_feed().subscribe();
        let mut headers = HeaderMap::new();
        headers.insert(
            crate::services::data_policy::DATA_POLICY_HEADER,
            HeaderValue::from_static("no-train"),
        );
        headers.insert(
            crate::consts::HEADER_FALLBACKS,
            HeaderValue::from_static("private/model"),
        );
        let body = Bytes::from_static(
            br#"{"model":"train/model","messages":[{"role":"user","content":"hello"}]}"#,
        );

        let response = attempt_loop(
            &state,
            Method::POST,
            "/v1/chat/completions",
            &headers,
            body,
            RouteKind::OpenAi,
        )
        .await
        .unwrap();

        assert_eq!(response.status(), StatusCode::OK);
        let _ = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        assert!(train.received_requests().await.unwrap().is_empty());
        assert_eq!(private.received_requests().await.unwrap().len(), 1);
        let record = live.recv().await.unwrap();
        assert_eq!(record.data_policy.as_deref(), Some("no-train"));
        assert_eq!(record.served_provider.as_deref(), Some("zen"));
    }

    #[tokio::test]
    #[allow(clippy::too_many_lines, reason = "one table-driven wire test")]
    async fn rejecting_chat_providers_never_get_prompt_cache_key_and_others_keep_it() {
        use std::collections::HashMap;

        use serde_json::json;
        use wiremock::matchers::method;
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let upstream = MockServer::start().await;
        Mock::given(method("POST"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({"id": "mock"})))
            .mount(&upstream)
            .await;
        let url = format!("{}/v1", upstream.uri());
        let state = AppState::with_seams(
            crate::configs::HubConfig::from_map(&HashMap::from([
                (
                    "LLM_HUB_PROFILES".into(),
                    "groq,fast,other,lookalike,gem,ovh".into(),
                ),
                ("LLM_HUB_GROQ_BASE_URL".into(), url.clone()),
                ("LLM_HUB_FAST_BASE_URL".into(), url.clone()),
                ("LLM_HUB_FAST_PROVIDER".into(), "groq".into()),
                ("LLM_HUB_OTHER_BASE_URL".into(), url.clone()),
                ("LLM_HUB_GEM_BASE_URL".into(), url.clone()),
                ("LLM_HUB_GEM_PROVIDER".into(), "gemini".into()),
                ("LLM_HUB_OVH_BASE_URL".into(), url.clone()),
                (
                    "LLM_HUB_LOOKALIKE_BASE_URL".into(),
                    format!("{url}?via=api.groq.com"),
                ),
            ]))
            .unwrap(),
            None,
            std::sync::Arc::new(
                crate::services::memory_credential_store::MemoryCredentialStore::default(),
            ),
            std::sync::Arc::new(crate::services::fake_gh_cli::FakeGhCli::new(
                crate::services::gh_cli::GhOutcome::Token("gho_test".into()),
            )),
        )
        .unwrap();
        let tools = json!([{"type": "function", "function": {"name": "t", "parameters": {}}}]);
        let mut with_session = HeaderMap::from_iter([(
            axum::http::header::CONTENT_TYPE,
            HeaderValue::from_static("application/json"),
        )]);
        with_session.insert("x-llm-hub-session-id", HeaderValue::from_static("ses-1"));
        let no_session = HeaderMap::from_iter([(
            axum::http::header::CONTENT_TYPE,
            HeaderValue::from_static("application/json"),
        )]);
        // (model, headers, caller key, expected key on the wire)
        let cases = [
            ("groq/openai/gpt-oss-120b", &with_session, None, None),
            (
                "groq/openai/gpt-oss-120b",
                &no_session,
                Some("explicit"),
                None,
            ),
            (
                "groq/openai/gpt-oss-120b",
                &with_session,
                Some("explicit"),
                None,
            ),
            ("fast/openai/gpt-oss-120b", &with_session, None, None),
            (
                "fast/openai/gpt-oss-120b",
                &no_session,
                Some("explicit"),
                None,
            ),
            ("gem/models/gemini-3-flash", &with_session, None, None),
            (
                "gem/models/gemini-3-flash",
                &no_session,
                Some("explicit"),
                None,
            ),
            ("ovh/Qwen3.8-27B", &with_session, None, None),
            ("ovh/Qwen3.8-27B", &no_session, Some("explicit"), None),
            ("other/azure/gpt-5", &with_session, None, Some("hub-")),
            (
                "lookalike/openai/gpt-oss-120b",
                &no_session,
                Some("explicit"),
                Some("explicit"),
            ),
            (
                "other/openai/gpt-oss-120b",
                &no_session,
                Some("explicit"),
                Some("explicit"),
            ),
        ];
        for (id, headers, key, expected) in cases {
            let mut body = json!({
                "model": id,
                "messages": [{"role": "system", "content": "s"}, {"role": "user", "content": "hi"}],
                "tools": tools,
            });
            if let Some(key) = key {
                body["prompt_cache_key"] = json!(key);
            }
            let response = attempt_loop(
                &state,
                Method::POST,
                "/v1/chat/completions",
                headers,
                Bytes::from(body.to_string()),
                RouteKind::OpenAi,
            )
            .await
            .unwrap();
            assert_eq!(response.status(), StatusCode::OK, "{id}");
            let requests = upstream.received_requests().await.unwrap();
            let sent = requests.last().unwrap().body_json::<Value>().unwrap();
            let wire = sent["prompt_cache_key"].as_str();
            match expected {
                Some("hub-") => assert!(wire.is_some_and(|k| k.starts_with("hub-")), "{id}"),
                _ => assert_eq!(wire, expected, "{id} {key:?}"),
            }
            assert_eq!(sent["tools"], tools, "{id}");
            assert_eq!(sent["messages"], body["messages"], "{id}");
        }
    }

    #[tokio::test]
    #[allow(
        clippy::too_many_lines,
        reason = "covers three profiles and both cache-hint branches in one readable test"
    )]
    async fn bedrock_chat_cache_auto_detects_for_any_profile_and_a_pin_overrides_it() {
        use std::collections::HashMap;

        use serde_json::json;
        use wiremock::matchers::method;
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let upstream = MockServer::start().await;
        Mock::given(method("POST"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({"id": "mock"})))
            .mount(&upstream)
            .await;
        let state = AppState::with_seams(
            crate::configs::HubConfig::from_map(&HashMap::from([
                ("LLM_HUB_PROFILES".into(), "llmgw,other,pinned".into()),
                (
                    "LLM_HUB_LLMGW_BASE_URL".into(),
                    format!("{}/v1", upstream.uri()),
                ),
                (
                    "LLM_HUB_OTHER_BASE_URL".into(),
                    format!("{}/v1", upstream.uri()),
                ),
                (
                    "LLM_HUB_PINNED_BASE_URL".into(),
                    format!("{}/v1", upstream.uri()),
                ),
                ("LLM_HUB_PINNED_BEDROCK_CHAT_CACHE".into(), "false".into()),
            ]))
            .unwrap(),
            None,
            std::sync::Arc::new(
                crate::services::memory_credential_store::MemoryCredentialStore::default(),
            ),
            std::sync::Arc::new(crate::services::fake_gh_cli::FakeGhCli::new(
                crate::services::gh_cli::GhOutcome::Token("gho_test".into()),
            )),
        )
        .unwrap();
        let headers = HeaderMap::from_iter([(
            axum::http::header::CONTENT_TYPE,
            HeaderValue::from_static("application/json"),
        )]);
        let cases = [
            (
                "llmgw/bedrock/claude-haiku-5-5",
                "/v1/chat/completions",
                true,
            ),
            (
                "llmgw/bedrock/anthropic.claude-haiku-5-5",
                "/v1/chat/completions",
                true,
            ),
            ("llmgw/claude-haiku-5-5", "/v1/chat/completions", true),
            (
                "llmgw/anthropic.claude-haiku-5-5",
                "/v1/chat/completions",
                true,
            ),
            ("llmgw/azure/gpt-6.2-sol", "/v1/chat/completions", false),
            (
                "llmgw/azure/claude-haiku-5-5",
                "/v1/chat/completions",
                false,
            ),
            (
                // Not gated on the profile's name: any remote, non-Copilot profile qualifies.
                "other/bedrock/claude-haiku-5-5",
                "/v1/chat/completions",
                true,
            ),
            (
                // A profile pinned off with LLM_HUB_<NAME>_BEDROCK_CHAT_CACHE=false overrides auto-detect.
                "pinned/bedrock/claude-haiku-5-5",
                "/v1/chat/completions",
                false,
            ),
            ("llmgw/bedrock/claude-haiku-5-5", "/v1/responses", false),
        ];

        for (id, path, marked) in cases {
            let mut body =
                json!({"model": id, "messages": [{"role": "system", "content": "prefix"}]});
            let response = attempt_loop(
                &state,
                Method::POST,
                path,
                &headers,
                Bytes::from(body.to_string()),
                RouteKind::OpenAi,
            )
            .await
            .unwrap();
            assert_eq!(response.status(), StatusCode::OK, "{id} {path}");
            body["model"] = json!(ModelId::parse(id).unwrap().model);
            if marked {
                body["messages"][0]["content"] = json!([
                    {"type": "text", "text": "prefix", "cache_control": {"type": "ephemeral"}}
                ]);
            }
            let requests = upstream.received_requests().await.unwrap();
            let request = requests.last().unwrap();
            assert_eq!(request.url.path(), path);
            let mut sent = request.body_json::<Value>().unwrap();
            // Azure models get a hub-derived `prompt_cache_key` and nothing else.
            if id.starts_with("llmgw/azure/") {
                let key = sent["prompt_cache_key"].as_str().unwrap_or_default();
                assert!(key.starts_with("hub-"), "{id} {path}");
                sent.as_object_mut().unwrap().remove("prompt_cache_key");
            }
            assert_eq!(sent, body, "{id} {path}");
        }
        assert_eq!(
            upstream.received_requests().await.unwrap().len(),
            cases.len()
        );
    }

    #[tokio::test]
    async fn response_evidence_keeps_only_endpoint_categories_and_compatibility() {
        let upstream = wiremock::MockServer::start().await;
        let state = azure_state(&upstream);
        let body = serde_json::json!({"tools":[{"type":"function"}],"reasoning_effort":"high"});
        let evidence = response_evidence(
            &state,
            "llmgw/azure/gpt-6.1-sol-2026-09-29",
            false,
            Some(ApiShape::ChatCompletions),
            ApiShape::from_upstream_path("/responses?private=value"),
            &body,
        );
        assert_eq!(evidence["upstream_endpoint"], "/responses");
        assert_eq!(evidence["azure_tools_need_responses"], true);
        assert!(evidence["price_card"].is_null());
        assert!(!evidence.to_string().contains("private"));
    }

    fn azure_state(upstream: &wiremock::MockServer) -> AppState {
        use std::collections::HashMap;
        AppState::with_seams(
            crate::configs::HubConfig::from_map(&HashMap::from([
                ("LLM_HUB_PROFILES".into(), "llmgw".into()),
                (
                    "LLM_HUB_LLMGW_BASE_URL".into(),
                    format!("{}/v1", upstream.uri()),
                ),
            ]))
            .unwrap(),
            None,
            std::sync::Arc::new(
                crate::services::memory_credential_store::MemoryCredentialStore::default(),
            ),
            std::sync::Arc::new(crate::services::fake_gh_cli::FakeGhCli::new(
                crate::services::gh_cli::GhOutcome::Token("gho_test".into()),
            )),
        )
        .unwrap()
    }

    async fn azure_send(
        state: &AppState,
        upstream: &wiremock::MockServer,
        id: &str,
        path: &str,
        extra: Value,
    ) -> (wiremock::Request, String) {
        use serde_json::json;
        let tools = json!([{"type": "function", "function": {"name": "lookup",
            "parameters": {"type": "object", "properties": {}}}}]);
        let mut body = json!({
            "model": id,
            "messages": [
                {"role": "user", "content": "hi"},
                {"role": "assistant", "content": null, "tool_calls": [{"id": "call_0",
                    "type": "function", "function": {"name": "lookup", "arguments": "{}"}}]},
                {"role": "tool", "tool_call_id": "call_0", "content": "ok"},
            ],
            "tools": tools,
        });
        if path == "/v1/responses" {
            body = json!({"model": id, "input": "hi", "tools": [{"type": "function",
                "name": "lookup", "parameters": {}}]});
        }
        for (k, v) in extra.as_object().unwrap() {
            body[k] = v.clone();
        }
        let headers = HeaderMap::from_iter([(
            axum::http::header::CONTENT_TYPE,
            HeaderValue::from_static("application/json"),
        )]);
        let response = attempt_loop(
            state,
            Method::POST,
            path,
            &headers,
            Bytes::from(body.to_string()),
            RouteKind::OpenAi,
        )
        .await
        .unwrap();
        assert_eq!(response.status(), StatusCode::OK, "{id}");
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        let sent = upstream.received_requests().await.unwrap().pop().unwrap();
        (sent, String::from_utf8_lossy(&bytes).into_owned())
    }

    #[tokio::test]
    #[allow(
        clippy::too_many_lines,
        reason = "one table of routing cases against one mock upstream"
    )]
    async fn azure_function_tools_with_reasoning_use_upstream_responses() {
        use serde_json::json;
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let upstream = MockServer::start().await;
        for (p, reply) in [
            ("/v1/chat/completions", json!({"id": "c", "choices": []})),
            (
                "/v1/responses",
                json!({"id": "resp_1", "status": "completed",
                    "output": [{"type": "function_call", "id": "fc_1", "call_id": "call_1",
                                "name": "lookup", "arguments": "{\"q\":1}"}],
                    "usage": {"input_tokens": 3, "output_tokens": 1}}),
            ),
        ] {
            Mock::given(method("POST"))
                .and(path(p))
                .respond_with(ResponseTemplate::new(200).set_body_json(reply))
                .mount(&upstream)
                .await;
        }
        let state = azure_state(&upstream);
        let chat = "/v1/chat/completions";
        let sol = "llmgw/azure/gpt-6.1-sol-2026-09-29";
        let sol_model = Some("azure/gpt-6.1-sol-2026-09-29");
        let lookup = json!([{"type": "function", "function": {"name": "lookup"}}]);
        // (model, path, extra fields, sent upstream model when bridged to /v1/responses)
        let cases = [
            (
                "llmgw/azure/gpt-6.3-astra",
                chat,
                json!({}),
                Some("azure/gpt-6.3-astra"),
            ),
            (
                "llmgw/azure/gpt-6.3-astra-2026-12-11",
                chat,
                json!({"reasoning_effort": "high", "prompt_cache_key": "client-key"}),
                Some("azure/gpt-6.3-astra-2026-12-11"),
            ),
            (
                "llmgw/azure/gpt-6.3-astra[1m]",
                chat,
                json!({"reasoning_effort": "low"}),
                Some("azure/gpt-6.3-astra"),
            ),
            (
                "llmgw/azure/gpt-6.3-astra",
                chat,
                json!({"reasoning_effort": "none"}),
                None,
            ),
            (
                "llmgw/azure/gpt-6.3-astra",
                chat,
                json!({"tools": []}),
                None,
            ),
            (
                "llmgw/azure/gpt-6.3-astra",
                chat,
                json!({"tools": [{"type": "web_search"}]}),
                None,
            ),
            (
                "llmgw/azure/gpt-6.3-astra",
                chat,
                json!({"tools": [lookup[0].clone(), {"type": "web_search"}]}),
                None,
            ),
            (
                "llmgw/azure/gpt-6.3-astra",
                "/v1/responses",
                json!({}),
                None,
            ),
            (sol, chat, json!({}), sol_model),
            (sol, chat, json!({"reasoning_effort": "high"}), sol_model),
            (sol, chat, json!({"reasoning_effort": "none"}), None),
            (sol, chat, json!({"tools": []}), None),
            ("llmgw/azure/gpt-6.1-sol", chat, json!({}), None),
            ("llmgw/azure/gpt-6.2-sol", chat, json!({}), None),
            ("llmgw/azure/gpt-6.3-astrafoo", chat, json!({}), None),
            (
                "llmgw/azure/gpt-6.3-astra-2026-12-12",
                chat,
                json!({}),
                None,
            ),
            (
                "llmgw/azure/gpt-6.3-astra-2026-12-11-x",
                chat,
                json!({}),
                None,
            ),
        ];
        for (id, req_path, extra, bridged) in cases {
            let (sent, text) = azure_send(&state, &upstream, id, req_path, extra.clone()).await;
            let Some(model) = bridged else {
                assert_eq!(sent.url.path(), req_path, "{id} {extra}");
                continue;
            };
            assert_eq!(sent.url.path(), "/v1/responses", "{id}");
            let sent_body = sent.body_json::<Value>().unwrap();
            assert_eq!(sent_body["model"], model, "{id}");
            if let Some(key) = extra.get("prompt_cache_key") {
                assert_eq!(&sent_body["prompt_cache_key"], key);
            } else if model.starts_with("azure/") {
                assert!(
                    sent_body["prompt_cache_key"]
                        .as_str()
                        .unwrap()
                        .starts_with("hub-")
                );
            }
            assert_eq!(sent_body["tools"][0]["name"], "lookup");
            assert!(sent_body.get("messages").is_none());
            assert_eq!(sent_body["input"][1]["type"], "function_call");
            assert_eq!(sent_body["input"][2]["type"], "function_call_output");
            assert_eq!(sent_body["input"][2]["call_id"], "call_0");
            match extra.get("reasoning_effort") {
                Some(effort) => assert_eq!(sent_body["reasoning"]["effort"], *effort),
                None => assert!(sent_body.get("reasoning").is_none()),
            }
            let reply: Value = serde_json::from_str(&text).unwrap();
            let call = &reply["choices"][0]["message"]["tool_calls"][0];
            assert_eq!(call["id"], "call_1", "{text}");
            assert_eq!(call["function"]["name"], "lookup");
            assert_eq!(call["function"]["arguments"], "{\"q\":1}");
            assert_eq!(reply["choices"][0]["finish_reason"], "tool_calls");
        }
    }

    #[tokio::test]
    async fn azure_responses_ping_retires_a_cold_stream_and_records_success() {
        use crate::services::keep_warm::CachedPrompt;
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let upstream = MockServer::start().await;
        Mock::given(wiremock::matchers::method("POST"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "usage":{"input_tokens":4096,"input_tokens_details":{"cached_tokens":0},"output_tokens":1}
            })))
            .mount(&upstream).await;
        let state = azure_state(&upstream);
        let registry = state.keep_warm();
        let now = Instant::now();
        registry.touch_with(
            ("worker".into(), "stream".into()),
            br#"{"input":"hi","prompt_cache_key":"original"}"#,
            &ModelId::parse("llmgw/azure/gpt-6.3-astra").unwrap(),
            now,
            CachedPrompt {
                tokens: 4096,
                card: crate::configs::PriceCard::default(),
            },
            PingTarget {
                shape: ApiShape::Responses,
                path: "/responses".into(),
                beta: None,
                client_session: Some(HeaderValue::from_static("stable")),
            },
        );
        let plan = registry
            .take_due(
                now + crate::consts::KEEP_WARM_PING_INTERVAL,
                Duration::from_mins(30),
            )
            .pop()
            .unwrap();
        send_keep_warm_ping(&state, plan).await;
        let snapshot = registry.snapshot(Instant::now());
        assert!(snapshot.history[0].ok);
        assert!(snapshot.streams.is_empty());
        assert_eq!(registry.skip_counts()["dropped_ping_miss"], 1);
        let sent = upstream.received_requests().await.unwrap().pop().unwrap();
        assert_eq!(sent.headers[CLIENT_SESSION], "stable");
        assert_eq!(
            sent.body_json::<Value>().unwrap()["prompt_cache_key"],
            "original"
        );
    }

    #[test]
    fn azure_ping_requires_explicit_miss_evidence() {
        assert!(azure_ping_missed(
            br#"{"usage":{"prompt_tokens":100,"prompt_tokens_details":{"cached_tokens":0}}}"#
        ));
        assert!(!azure_ping_missed(
            br#"{"usage":{"input_tokens":100,"input_tokens_details":{"cached_tokens":90}}}"#
        ));
        assert!(!azure_ping_missed(br#"{"usage":{"input_tokens":100}}"#));
        assert!(!azure_ping_missed(
            br#"{"usage":{"input_tokens":0,"input_tokens_details":{"cached_tokens":0}}}"#
        ));
        assert!(!azure_ping_missed(b""));
    }

    #[tokio::test]
    async fn astra_streamed_tool_call_arrives_as_chat_deltas() {
        use std::fmt::Write as _;

        use serde_json::json;
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let upstream = MockServer::start().await;
        let events = [
            json!({"type": "response.created", "response": {"id": "resp_s", "created_at": 100}}),
            json!({"type": "response.output_item.added", "output_index": 0,
                   "item": {"type": "function_call", "call_id": "call_1", "name": "lookup"}}),
            json!({"type": "response.function_call_arguments.delta", "output_index": 0, "delta": "{\"q\":"}),
            json!({"type": "response.function_call_arguments.delta", "output_index": 0, "delta": "1}"}),
            json!({"type": "response.output_item.done", "output_index": 0,
                   "item": {"type": "function_call", "call_id": "call_1", "name": "lookup",
                            "arguments": "{\"q\":1}"}}),
            json!({"type": "response.completed", "response": {"id": "resp_s",
                   "status": "completed", "usage": {"input_tokens": 3, "output_tokens": 1}}}),
        ];
        let mut sse = String::new();
        for e in &events {
            let _ = write!(sse, "event: {}\ndata: {e}\n\n", e["type"].as_str().unwrap());
        }
        Mock::given(method("POST"))
            .and(path("/v1/responses"))
            .respond_with(
                ResponseTemplate::new(200).set_body_raw(sse.as_bytes(), "text/event-stream"),
            )
            .mount(&upstream)
            .await;
        let state = azure_state(&upstream);

        let (sent, text) = azure_send(
            &state,
            &upstream,
            "llmgw/azure/gpt-6.3-astra",
            "/v1/chat/completions",
            json!({"stream": true, "reasoning_effort": "medium", "prompt_cache_key": "example-session"}),
        )
        .await;

        assert_eq!(sent.url.path(), "/v1/responses");
        assert!(sent.headers.contains_key("x-client-session-id"));
        let sent_body = sent.body_json::<Value>().unwrap();
        assert_eq!(sent_body["model"], "azure/gpt-6.3-astra");
        assert_eq!(sent_body["stream"], true);
        assert_eq!(sent_body["tools"][0]["name"], "lookup");
        assert_eq!(sent_body["reasoning"]["effort"], "medium");
        assert_eq!(sent_body["input"][1]["call_id"], "call_0");
        assert_eq!(sent_body["input"][2]["type"], "function_call_output");
        assert_eq!(sent_body["input"][2]["output"], "ok");
        let chunks: Vec<Value> = text
            .lines()
            .filter_map(|l| l.strip_prefix("data: "))
            .filter(|d| *d != "[DONE]")
            .map(|d| serde_json::from_str(d).unwrap())
            .collect();
        let calls: Vec<&Value> = chunks
            .iter()
            .filter_map(|c| c.pointer("/choices/0/delta/tool_calls/0"))
            .collect();
        assert_eq!(calls[0]["id"], "call_1", "{text}");
        assert_eq!(calls[0]["function"]["name"], "lookup");
        let args: String = calls
            .iter()
            .filter_map(|c| c.pointer("/function/arguments").and_then(Value::as_str))
            .collect();
        assert_eq!(args, "{\"q\":1}", "{text}");
        assert!(text.contains("\"finish_reason\":\"tool_calls\""), "{text}");
        assert!(text.trim_end().ends_with("data: [DONE]"), "{text}");
    }

    mod copilot_routing {
        use std::collections::HashMap;
        use std::sync::Arc;

        use serde_json::json;
        use wiremock::matchers::{body_partial_json, method, path};
        use wiremock::{Mock, MockServer, Request, ResponseTemplate};

        use super::*;
        use crate::configs::{CopilotFlow, HubConfig};
        use crate::consts::HEADER_FALLBACKS;
        use crate::schemas::upstream_model::UpstreamModel;
        use crate::services::copilot_auto::AutoTurn;
        use crate::services::credential_store::CredentialStore;
        use crate::services::fake_gh_cli::FakeGhCli;
        use crate::services::gh_cli::GhOutcome;
        use crate::services::memory_credential_store::MemoryCredentialStore;

        const PROFILE: &str = "copilot";
        const NATIVE_ID: &str = "claude-opus-4-5";
        const NATIVE_UPSTREAM_ID: &str = "claude-opus-4.5";
        const TRANSLATED_ID: &str = "claude-sonnet-4-5";
        const TRANSLATED_UPSTREAM_ID: &str = "claude-sonnet-4.5";
        const PLAIN_ID: &str = "gpt-4.1";
        const CHAT_CLAUDE_ID: &str = "claude-sonnet-5-6";
        const CHAT_CLAUDE_UPSTREAM_ID: &str = "claude-sonnet-5.6";
        const UPSTREAM_CHAT_PATH: &str = "/chat/completions";
        const CALLER_ANTHROPIC_VERSION: &str = "2023-01-01";

        struct Copilot {
            state: AppState,
            upstream: MockServer,
            // Kept alive for the session lookup.
            _github: MockServer,
        }

        async fn copilot() -> Copilot {
            copilot_with_store(None).await
        }

        async fn copilot_with_store(sqlite: Option<Store>) -> Copilot {
            let github = MockServer::start().await;
            let upstream = MockServer::start().await;
            Mock::given(method("GET"))
                .and(path("/copilot_internal/user"))
                .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                    "chat_enabled": true,
                    "endpoints": {"api": upstream.uri()},
                })))
                .mount(&github)
                .await;
            let vars: HashMap<String, String> = [
                ("LLM_HUB_PROFILES", PROFILE.to_string()),
                ("LLM_HUB_COPILOT_BASE_URL", "http://127.0.0.1:9".to_string()),
                (
                    "LLM_HUB_COPILOT_AUTH",
                    CopilotFlow::Opencode.auth_value().to_string(),
                ),
                ("LLM_HUB_COPILOT_GITHUB_API_URL", github.uri()),
            ]
            .into_iter()
            .map(|(key, value)| (key.to_string(), value))
            .collect();
            let store = MemoryCredentialStore::default();
            store
                .set(
                    &CopilotFlow::Opencode.credential_account("github.com"),
                    "gho_login",
                )
                .unwrap();
            let gh = FakeGhCli::new(GhOutcome::Token("gho_gh".to_string()));
            let state = AppState::with_seams(
                HubConfig::from_map(&vars).unwrap(),
                sqlite,
                Arc::new(store),
                Arc::new(gh),
            )
            .unwrap();
            state.set_upstream_models(
                PROFILE,
                HashMap::from([
                    (NATIVE_ID.to_string(), entry(NATIVE_UPSTREAM_ID, true)),
                    (
                        TRANSLATED_ID.to_string(),
                        entry(TRANSLATED_UPSTREAM_ID, false),
                    ),
                    (PLAIN_ID.to_string(), entry(PLAIN_ID, false)),
                    (
                        CHAT_CLAUDE_ID.to_string(),
                        entry(CHAT_CLAUDE_UPSTREAM_ID, false),
                    ),
                ]),
            );
            Copilot {
                state,
                upstream,
                _github: github,
            }
        }

        fn entry(upstream_id: &str, native_messages: bool) -> UpstreamModel {
            UpstreamModel {
                upstream_id: upstream_id.to_string(),
                native_messages,
            }
        }

        fn anthropic_body(model: &str, stream: bool) -> Value {
            json!({
                "model": format!("{PROFILE}/{model}"),
                "max_tokens": 64,
                "stream": stream,
                "thinking": {"type": "enabled", "budget_tokens": 1024},
                "messages": [{"role": "user", "content": "hi"}],
            })
        }

        fn client_headers() -> HeaderMap {
            let mut headers = HeaderMap::new();
            headers.insert("content-type", HeaderValue::from_static("application/json"));
            headers
        }

        fn with_caller_version(mut headers: HeaderMap) -> HeaderMap {
            headers.insert(
                HEADER_ANTHROPIC_VERSION,
                HeaderValue::from_static(CALLER_ANTHROPIC_VERSION),
            );
            headers
        }

        fn chat_completion() -> ResponseTemplate {
            ResponseTemplate::new(200).set_body_json(json!({
                "id": "chatcmpl-1",
                "choices": [{
                    "index": 0,
                    "message": {"role": "assistant", "content": "translated"},
                    "finish_reason": "stop",
                }],
                "usage": {"prompt_tokens": 3, "completion_tokens": 1},
            }))
        }

        async fn send(
            copilot: &Copilot,
            headers: &HeaderMap,
            body: &Value,
            route: RouteKind,
        ) -> (u16, Bytes) {
            let path = match route {
                RouteKind::Anthropic => MESSAGES_ENDPOINT,
                RouteKind::OpenAi => "/v1/chat/completions",
            };
            let response = attempt_loop(
                &copilot.state,
                Method::POST,
                path,
                headers,
                Bytes::from(body.to_string()),
                route,
            )
            .await
            .unwrap();
            let status = response.status().as_u16();
            let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
                .await
                .unwrap();
            (status, bytes)
        }

        /// Like `send`, for the response headers instead of the body.
        async fn send_for_headers(
            copilot: &Copilot,
            headers: &HeaderMap,
            body: &Value,
            route: RouteKind,
        ) -> HeaderMap {
            let path = match route {
                RouteKind::Anthropic => MESSAGES_ENDPOINT,
                RouteKind::OpenAi => "/v1/chat/completions",
            };
            attempt_loop(
                &copilot.state,
                Method::POST,
                path,
                headers,
                Bytes::from(body.to_string()),
                route,
            )
            .await
            .unwrap()
            .headers()
            .clone()
        }

        fn header<'h>(headers: &'h HeaderMap, name: &str) -> Option<&'h str> {
            headers.get(name).map(|value| value.to_str().unwrap())
        }

        async fn requests_to(copilot: &Copilot, wanted: &str) -> Vec<Request> {
            copilot
                .upstream
                .received_requests()
                .await
                .unwrap()
                .into_iter()
                .filter(|request| request.url.path() == wanted)
                .collect()
        }

        fn sent_json(request: &Request) -> Value {
            serde_json::from_slice(&request.body).unwrap()
        }

        #[tokio::test]
        async fn native_claude_model_gets_the_original_body_dotted_on_v1_messages() {
            let copilot = copilot().await;
            let reply = r#"{"id":"msg_1","type":"message","role":"assistant","content":[{"type":"text","text":"native"}],"usage":{"input_tokens":3,"output_tokens":1}}"#;
            Mock::given(method("POST"))
                .and(path(MESSAGES_ENDPOINT))
                .respond_with(
                    ResponseTemplate::new(200).set_body_raw(reply.as_bytes(), "application/json"),
                )
                .mount(&copilot.upstream)
                .await;
            let body = anthropic_body(NATIVE_ID, false);

            let (status, bytes) = send(
                &copilot,
                &with_caller_version(client_headers()),
                &body,
                RouteKind::Anthropic,
            )
            .await;

            assert_eq!(status, 200);
            assert_eq!(bytes, reply.as_bytes());
            let sent = requests_to(&copilot, MESSAGES_ENDPOINT).await;
            assert_eq!(sent.len(), 1);
            let mut expected = body.clone();
            expected["model"] = json!(NATIVE_UPSTREAM_ID);
            expected["thinking"] = json!({"type": "adaptive"});
            expected["output_config"] = json!({"effort": "low"});
            expected["messages"] = json!([{"role": "user", "content": [
                {"type": "text", "text": "hi", "cache_control": {"type": "ephemeral"}}
            ]}]);
            assert_eq!(sent_json(&sent[0]), expected);
            assert_eq!(
                sent[0].headers.get(HEADER_ANTHROPIC_VERSION).unwrap(),
                CALLER_ANTHROPIC_VERSION
            );
            assert!(requests_to(&copilot, UPSTREAM_CHAT_PATH).await.is_empty());
        }

        const CLAUDE_SESSION: &str = "keep-warm-session";
        const CACHED_NATIVE_REPLY: &str = r#"{"id":"msg_1","type":"message","role":"assistant","content":[{"type":"text","text":"native"}],"usage":{"input_tokens":3,"output_tokens":1,"cache_read_input_tokens":4096}}"#;
        const CACHED_CHAT_REPLY: &str = r#"{"id":"chatcmpl-1","choices":[{"index":0,"message":{"role":"assistant","content":"translated"},"finish_reason":"stop"}],"usage":{"prompt_tokens":4100,"completion_tokens":1,"prompt_tokens_details":{"cached_tokens":4096}}}"#;

        async fn mount_cached_native_reply(copilot: &Copilot) {
            Mock::given(method("POST"))
                .and(path(MESSAGES_ENDPOINT))
                .respond_with(
                    ResponseTemplate::new(200)
                        .set_body_raw(CACHED_NATIVE_REPLY.as_bytes(), "application/json"),
                )
                .mount(&copilot.upstream)
                .await;
        }

        fn keep_warm_cap() -> Duration {
            Duration::from_mins(30)
        }

        /// Polls for a due keep-warm ping, as the loop does once the stream has been idle long enough.
        async fn due_pings(copilot: &Copilot) -> Vec<crate::services::keep_warm::PingPlan> {
            for _ in 0..200 {
                let now = std::time::Instant::now() + crate::consts::KEEP_WARM_PING_INTERVAL;
                let plans = copilot.state.keep_warm().take_due(now, keep_warm_cap());
                if !plans.is_empty() {
                    return plans;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            Vec::new()
        }

        #[tokio::test]
        async fn native_invalid_thinking_signature_retries_once_without_thinking_blocks() {
            let copilot = copilot().await;
            let bad = r#"{"type":"error","error":{"type":"invalid_request_error","message":"messages.1.content.0: Invalid signature in thinking block. The block is bound to a different conversation."}}"#;
            Mock::given(method("POST"))
                .and(path(MESSAGES_ENDPOINT))
                .and(wiremock::matchers::body_string_contains(
                    "\"signature\":\"foreign\"",
                ))
                .respond_with(
                    ResponseTemplate::new(400).set_body_raw(bad.as_bytes(), "application/json"),
                )
                .mount(&copilot.upstream)
                .await;
            Mock::given(method("POST"))
                .and(path(MESSAGES_ENDPOINT))
                .respond_with(
                    ResponseTemplate::new(200)
                        .set_body_raw(CACHED_NATIVE_REPLY.as_bytes(), "application/json"),
                )
                .mount(&copilot.upstream)
                .await;
            let mut body = anthropic_body(NATIVE_ID, false);
            body["messages"] = json!([
                {"role": "user", "content": "hi"},
                {"role": "assistant", "content": [
                    {"type": "thinking", "thinking": "t", "signature": "foreign"},
                    {"type": "text", "text": "yo"}]},
                {"role": "user", "content": "again"}
            ]);

            let (status, _) = send(
                &copilot,
                &with_caller_version(client_headers()),
                &body,
                RouteKind::Anthropic,
            )
            .await;

            assert_eq!(status, 200);
            let sent = requests_to(&copilot, MESSAGES_ENDPOINT).await;
            assert_eq!(sent.len(), 2);
            assert!(sent[0].body.windows(7).any(|w| w == b"foreign"));
            let retried = sent_json(&sent[1]);
            let blocks = retried["messages"][1]["content"].as_array().unwrap();
            assert_eq!(blocks.len(), 1);
            assert_eq!(blocks[0]["type"], "text");
        }

        #[tokio::test]
        async fn field_rejection_then_escaped_binding_400_strips_thinking_in_one_more_retry() {
            let copilot = copilot().await;
            let extra =
                r#"{"error":{"message":"context_management: Extra inputs are not permitted"}}"#;
            let bound = r#"{"type":"error","error":{"type":"invalid_request_error","message":"messages.17.content.0: Invalid \u0060signature\u0060 in \u0060thinking\u0060 block. The block is bound to a different conversation."}}"#;
            for (text, once) in [(extra, true), (bound, true)] {
                let mock = Mock::given(method("POST"))
                    .and(path(MESSAGES_ENDPOINT))
                    .respond_with(
                        ResponseTemplate::new(400)
                            .set_body_raw(text.as_bytes(), "application/json"),
                    );
                if once {
                    mock.up_to_n_times(1).mount(&copilot.upstream).await;
                }
            }
            Mock::given(method("POST"))
                .and(path(MESSAGES_ENDPOINT))
                .respond_with(
                    ResponseTemplate::new(200)
                        .set_body_raw(CACHED_NATIVE_REPLY.as_bytes(), "application/json"),
                )
                .mount(&copilot.upstream)
                .await;
            let mut body = anthropic_body(NATIVE_ID, false);
            body["context_management"] = json!({"edits": []});
            body["messages"] = json!([
                {"role": "user", "content": "hi"},
                {"role": "assistant", "content": [
                    {"type": "thinking", "thinking": "t", "signature": "foreign"},
                    {"type": "text", "text": "yo"}]},
                {"role": "user", "content": "again"}
            ]);

            let (status, _) = send(
                &copilot,
                &with_caller_version(client_headers()),
                &body,
                RouteKind::Anthropic,
            )
            .await;

            assert_eq!(status, 200);
            let sent = requests_to(&copilot, MESSAGES_ENDPOINT).await;
            assert_eq!(sent.len(), 3);
            let last = sent_json(&sent[2]);
            assert!(last.get("context_management").is_none());
            let blocks = last["messages"][1]["content"].as_array().unwrap();
            assert_eq!(blocks.len(), 1);
            assert_eq!(blocks[0]["type"], "text");
        }

        #[tokio::test]
        async fn chat_invalid_thinking_signature_retries_once_without_reasoning_fields() {
            let copilot = copilot().await;
            let bad = r#"{"error":{"message":"messages.17.content.0: Invalid \u0060signature\u0060 in \u0060thinking\u0060 block. The block is bound to a different conversation."}}"#;
            Mock::given(method("POST"))
                .and(path(UPSTREAM_CHAT_PATH))
                .and(wiremock::matchers::body_string_contains("foreign"))
                .respond_with(
                    ResponseTemplate::new(400).set_body_raw(bad.as_bytes(), "application/json"),
                )
                .mount(&copilot.upstream)
                .await;
            Mock::given(method("POST"))
                .and(path(UPSTREAM_CHAT_PATH))
                .respond_with(ResponseTemplate::new(200).set_body_raw(
                    br#"{"id":"c","object":"chat.completion","choices":[{"index":0,"message":{"role":"assistant","content":"ok"},"finish_reason":"stop"}]}"#.as_slice(),
                    "application/json",
                ))
                .mount(&copilot.upstream)
                .await;
            let body = json!({"model": format!("{PROFILE}/{TRANSLATED_ID}"), "stream": false, "messages": [
                {"role": "user", "content": "hi"},
                {"role": "assistant", "content": "yo", "reasoning_text": "t", "reasoning_opaque": "foreign", "reasoning_details": [{"x": 1}], "reasoning": "r", "reasoning_content": "c",
                 "tool_calls": [{"id": "a", "type": "function", "function": {"name": "f", "arguments": "{}"}}]},
                {"role": "tool", "tool_call_id": "a", "content": "r"}
            ]});

            let (status, _) = send(
                &copilot,
                &with_caller_version(client_headers()),
                &body,
                RouteKind::OpenAi,
            )
            .await;

            assert_eq!(status, 200);
            let sent = requests_to(&copilot, UPSTREAM_CHAT_PATH).await;
            assert_eq!(sent.len(), 2);
            let retried = sent_json(&sent[1]);
            let assistant = &retried["messages"][1];
            assert!(assistant.get("reasoning_opaque").is_none());
            for key in [
                "reasoning_text",
                "reasoning_details",
                "reasoning",
                "reasoning_content",
            ] {
                assert!(assistant.get(key).is_none(), "{key}");
            }
            assert_eq!(assistant["content"], "yo");
            assert_eq!(assistant["tool_calls"].as_array().unwrap().len(), 1);
        }

        #[tokio::test]
        async fn chat_invalid_thinking_signature_without_reasoning_fields_passes_through_once() {
            let copilot = copilot().await;
            let bad = r#"{"error":{"message":"Invalid \u0060signature\u0060 in \u0060thinking\u0060 block."}}"#;
            Mock::given(method("POST"))
                .and(path(CHAT_ENDPOINT))
                .respond_with(
                    ResponseTemplate::new(400).set_body_raw(bad.as_bytes(), "application/json"),
                )
                .mount(&copilot.upstream)
                .await;
            let body = json!({"model": format!("{PROFILE}/{TRANSLATED_ID}"), "stream": false, "messages": [
                {"role": "user", "content": "hi"},
                {"role": "assistant", "content": null,
                 "tool_calls": [{"id": "a", "type": "function", "function": {"name": "f", "arguments": "{}"}}]}
            ]});
            let (status, _) = send(
                &copilot,
                &with_caller_version(client_headers()),
                &body,
                RouteKind::OpenAi,
            )
            .await;
            assert_eq!(status, 400);
            assert_eq!(requests_to(&copilot, CHAT_ENDPOINT).await.len(), 1);
        }

        #[tokio::test]
        async fn chat_invalid_thinking_signature_repeated_400_is_retried_once() {
            let copilot = copilot().await;
            let bad = r#"{"error":{"message":"Invalid \u0060signature\u0060 in \u0060thinking\u0060 block."}}"#;
            Mock::given(method("POST"))
                .and(path(CHAT_ENDPOINT))
                .respond_with(
                    ResponseTemplate::new(400).set_body_raw(bad.as_bytes(), "application/json"),
                )
                .mount(&copilot.upstream)
                .await;
            let body = json!({"model": format!("{PROFILE}/{TRANSLATED_ID}"), "stream": false, "messages": [
                {"role": "user", "content": "hi"},
                {"role": "assistant", "content": null, "reasoning_opaque": "foreign",
                 "tool_calls": [{"id": "a", "type": "function", "function": {"name": "f", "arguments": "{}"}}]}
            ]});
            let (status, _) = send(
                &copilot,
                &with_caller_version(client_headers()),
                &body,
                RouteKind::OpenAi,
            )
            .await;
            assert_eq!(status, 400);
            let sent = requests_to(&copilot, CHAT_ENDPOINT).await;
            assert_eq!(sent.len(), 2);
            assert!(sent_json(&sent[1])["messages"][1]["content"].is_null());
        }

        #[tokio::test]
        async fn chat_invalid_thinking_signature_retries_once_without_rejected_reasoning() {
            let copilot = copilot().await;
            let bad = r#"{"error":{"message":"messages.2.content.0: Invalid `signature` in `thinking` block. The `thinking` block that preceded this one when it was created is missing from this request.","type":"invalid_request_error"}}"#;
            let sse = "data: {\"id\":\"c1\",\"choices\":[{\"index\":0,\"delta\":{\"content\":\"ok\"},\"finish_reason\":null}]}\n\ndata: {\"id\":\"c1\",\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"stop\"}]}\n\ndata: [DONE]\n\n";
            Mock::given(method("POST"))
                .and(path(UPSTREAM_CHAT_PATH))
                .and(wiremock::matchers::body_string_contains("rejected-opaque"))
                .respond_with(
                    ResponseTemplate::new(400).set_body_raw(bad.as_bytes(), "application/json"),
                )
                .mount(&copilot.upstream)
                .await;
            Mock::given(method("POST"))
                .and(path(UPSTREAM_CHAT_PATH))
                .respond_with(
                    ResponseTemplate::new(200).set_body_raw(sse.as_bytes(), "text/event-stream"),
                )
                .mount(&copilot.upstream)
                .await;
            let body = json!({
                "model": format!("{PROFILE}/{CHAT_CLAUDE_ID}"),
                "stream": true,
                "tools": [{"type": "function", "function": {"name": "bash", "parameters": {"type": "object"}}}],
                "messages": [
                    {"role": "user", "content": "hi"},
                    {"role": "assistant", "content": null,
                     "reasoning_opaque": "rejected-opaque",
                     "reasoning_text": "thinking it over",
                     "tool_calls": [{"id": "call_1", "type": "function",
                        "function": {"name": "bash", "arguments": "{}"}}]},
                    {"role": "tool", "tool_call_id": "call_1", "content": "done"},
                    {"role": "user", "content": "continue"}
                ],
            });

            let (status, reply) = send(&copilot, &client_headers(), &body, RouteKind::OpenAi).await;

            assert_eq!(
                status, 200,
                "a rejected reasoning signature must be retried without it"
            );
            assert!(String::from_utf8_lossy(&reply).contains("ok"));
            let sent = requests_to(&copilot, UPSTREAM_CHAT_PATH).await;
            assert_eq!(sent.len(), 2);
            let retried = sent_json(&sent[1]);
            let text = retried.to_string();
            assert!(!text.contains("rejected-opaque") && !text.contains("thinking it over"));
            assert_eq!(retried["tools"].as_array().unwrap().len(), 1);
            assert_eq!(retried["messages"].as_array().unwrap().len(), 4);
            assert_eq!(retried["messages"][1]["tool_calls"][0]["id"], "call_1");
            assert_eq!(retried["model"], CHAT_CLAUDE_UPSTREAM_ID);
            assert_eq!(retried["stream"], true);
            assert!(retried["messages"][1]["content"].is_null());
            assert_eq!(retried["messages"][2]["content"], "done");
            assert_eq!(retried["messages"][0]["content"], "hi");
        }

        #[tokio::test]
        async fn chat_invalid_thinking_signature_is_not_retried_for_non_assistant_fields() {
            let copilot = copilot().await;
            let bad = r#"{"error":{"message":"Invalid `signature` in `thinking` block.","type":"invalid_request_error"}}"#;
            Mock::given(method("POST"))
                .and(path(UPSTREAM_CHAT_PATH))
                .respond_with(
                    ResponseTemplate::new(400).set_body_raw(bad.as_bytes(), "application/json"),
                )
                .mount(&copilot.upstream)
                .await;
            let body = json!({
                "model": format!("{PROFILE}/{CHAT_CLAUDE_ID}"),
                "messages": [
                    {"role": "user", "content": "hi", "reasoning_text": "u"},
                    {"role": "tool", "tool_call_id": "c", "content": "d", "reasoning_opaque": "t"}
                ],
            });

            let (status, _) = send(&copilot, &client_headers(), &body, RouteKind::OpenAi).await;

            assert_eq!(status, 400);
            assert_eq!(requests_to(&copilot, UPSTREAM_CHAT_PATH).await.len(), 1);
        }

        #[tokio::test]
        async fn native_claude_stream_is_kept_for_the_keep_warm_loop() {
            let copilot = copilot().await;
            mount_cached_native_reply(&copilot).await;
            let body = anthropic_body(NATIVE_ID, false);

            let (status, _) = send(
                &copilot,
                &with_caller_version(with_session(CLAUDE_SESSION)),
                &body,
                RouteKind::Anthropic,
            )
            .await;

            assert_eq!(status, 200);
            let plans = due_pings(&copilot).await;
            assert_eq!(plans.len(), 1);
            assert_eq!(plans[0].model_id.model, NATIVE_ID);
        }

        #[tokio::test]
        async fn a_chat_completions_stream_is_kept_and_pinged_on_its_own_path() {
            let copilot = copilot().await;
            Mock::given(method("POST"))
                .and(path(UPSTREAM_CHAT_PATH))
                .respond_with(
                    ResponseTemplate::new(200)
                        .set_body_raw(CACHED_CHAT_REPLY.as_bytes(), "application/json"),
                )
                .mount(&copilot.upstream)
                .await;
            let plain = json!({
                "model": format!("{PROFILE}/{PLAIN_ID}"),
                "stream": true,
                "max_tokens": 256,
                "messages": [
                    {"role": "system", "content": "You are terse."},
                    {"role": "user", "content": "hi"},
                ],
            });

            let (status, _) = send(
                &copilot,
                &with_session(CLAUDE_SESSION),
                &plain,
                RouteKind::OpenAi,
            )
            .await;

            assert_eq!(status, 200);
            let plans = due_pings(&copilot).await;
            assert_eq!(plans.len(), 1);
            assert_eq!(plans[0].target.shape, ApiShape::ChatCompletions);
            assert!(plans[0].target.path.ends_with("/chat/completions"));
            let ping: Value = serde_json::from_slice(&plans[0].body).unwrap();
            assert_eq!(ping["stream"], json!(false));
            assert_eq!(ping["max_tokens"], json!(1));
            assert_eq!(ping["messages"], plain["messages"]);
        }

        #[tokio::test]
        async fn a_chat_ping_goes_to_the_chat_path_with_the_capped_body() {
            let copilot = copilot().await;
            Mock::given(method("POST"))
                .and(path(UPSTREAM_CHAT_PATH))
                .respond_with(
                    ResponseTemplate::new(200)
                        .set_body_raw(CACHED_CHAT_REPLY.as_bytes(), "application/json"),
                )
                .mount(&copilot.upstream)
                .await;
            let plain = json!({
                "model": format!("{PROFILE}/{PLAIN_ID}"),
                "stream": true,
                "messages": [
                    {"role": "system", "content": "You are terse."},
                    {"role": "user", "content": "hi"},
                ],
            });
            send(
                &copilot,
                &with_session(CLAUDE_SESSION),
                &plain,
                RouteKind::OpenAi,
            )
            .await;
            let ping_plan = due_pings(&copilot).await.into_iter().next().unwrap();

            send_keep_warm_ping(&copilot.state, ping_plan).await;

            let sent = requests_to(&copilot, UPSTREAM_CHAT_PATH).await;
            assert_eq!(sent.len(), 2);
            let ping = sent_json(&sent[1]);
            assert_eq!(ping["stream"], json!(false));
            assert_eq!(ping["max_tokens"], json!(1));
            assert_eq!(copilot.state.keep_warm().ping_totals().0, 1);
        }

        fn config_with(extra: &[(&str, &str)]) -> HubConfig {
            let mut vars: HashMap<String, String> = [
                ("LLM_HUB_PROFILES", "remote,optout,home"),
                ("LLM_HUB_REMOTE_BASE_URL", "https://api.example.com/v1"),
                ("LLM_HUB_OPTOUT_BASE_URL", "https://other.example.com/v1"),
                ("LLM_HUB_OPTOUT_KEEP_WARM", "false"),
                ("LLM_HUB_HOME_BASE_URL", "http://127.0.0.1:11436/v1"),
            ]
            .into_iter()
            .map(|(key, value)| (key.to_string(), value.to_string()))
            .collect();
            vars.extend(
                extra
                    .iter()
                    .map(|(k, v)| ((*k).to_string(), (*v).to_string())),
            );
            HubConfig::from_map(&vars).unwrap()
        }

        #[test]
        fn the_first_byte_limit_skips_local_servers_and_yields_to_a_shorter_profile_timeout() {
            let config = config_with(&[("LLM_HUB_OPTOUT_TIMEOUT_MS", "5000")]);
            let default = config.first_byte_timeout.unwrap();
            assert_eq!(first_byte_limit(&config, "remote", 0), Some(default));
            assert_eq!(
                first_byte_limit(&config, "optout", 0),
                Some(Duration::from_secs(5))
            );
            assert_eq!(first_byte_limit(&config, "home", 0), None);
            let explicit = config_with(&[
                ("LLM_HUB_HOME_FIRST_BYTE_TIMEOUT_MS", "3000"),
                ("LLM_HUB_REMOTE_FIRST_BYTE_TIMEOUT_MS", "0"),
            ]);
            assert_eq!(
                first_byte_limit(&explicit, "home", 0),
                Some(Duration::from_secs(3))
            );
            assert_eq!(first_byte_limit(&explicit, "remote", 0), None);
            assert_eq!(first_byte_limit(&config, "missing", 0), None);
            let off = config_with(&[("LLM_HUB_FIRST_BYTE_TIMEOUT_MS", "0")]);
            assert_eq!(first_byte_limit(&off, "remote", 0), None);
        }

        #[test]
        fn a_long_prompt_raises_the_first_byte_limit_up_to_twice_the_limit() {
            let limit = Duration::from_secs(20);
            assert_eq!(prompt_scaled(limit, 0), limit);
            assert_eq!(prompt_scaled(limit, 50_000), limit);
            assert_eq!(prompt_scaled(limit, 165_000), Duration::from_secs(31));
            assert_eq!(prompt_scaled(limit, 900_000), Duration::from_secs(40));
            let config = config_with(&[("LLM_HUB_OPTOUT_TIMEOUT_MS", "25000")]);
            let default = config.first_byte_timeout.unwrap();
            assert_eq!(
                first_byte_limit(&config, "remote", 150_000),
                Some(default + Duration::from_secs(10))
            );
            assert_eq!(
                first_byte_limit(&config, "optout", 900_000),
                Some(Duration::from_secs(25)),
                "the profile timeout still caps the limit"
            );
        }

        #[test]
        fn keep_warm_applies_to_every_remote_profile_by_default() {
            let config = config_with(&[]);
            assert!(keep_warm_allowed(&config, "remote", "/chat/completions"));
            assert!(keep_warm_allowed(&config, "remote", "/responses"));
            assert!(keep_warm_allowed(&config, "remote", "/v1/messages"));
        }

        #[test]
        fn a_profile_can_opt_out_and_the_global_switch_still_wins() {
            let config = config_with(&[]);
            assert!(!keep_warm_allowed(&config, "optout", "/chat/completions"));
            let off = config_with(&[("LLM_HUB_KEEP_WARM", "false")]);
            assert!(!keep_warm_allowed(&off, "remote", "/chat/completions"));
        }

        #[test]
        fn local_servers_unknown_profiles_and_other_calls_are_left_out() {
            let config = config_with(&[]);
            assert!(!keep_warm_allowed(&config, "home", "/chat/completions"));
            assert!(!keep_warm_allowed(&config, "missing", "/chat/completions"));
            assert!(!keep_warm_allowed(&config, "remote", "/embeddings"));
            assert!(!keep_warm_allowed(
                &config,
                "remote",
                "/v1/messages/count_tokens"
            ));
        }

        #[tokio::test]
        async fn rejected_field_retry_keeps_the_body_that_was_accepted() {
            let copilot = copilot().await;
            let rejected =
                json!({"error": {"message": "context_management: Extra inputs are not permitted"}});
            Mock::given(method("POST"))
                .and(path(MESSAGES_ENDPOINT))
                .respond_with(ResponseTemplate::new(400).set_body_json(rejected))
                .up_to_n_times(1)
                .mount(&copilot.upstream)
                .await;
            mount_cached_native_reply(&copilot).await;
            let mut body = anthropic_body(NATIVE_ID, false);
            body["context_management"] = json!({"edits": []});

            let (status, _) = send(
                &copilot,
                &with_caller_version(with_session(CLAUDE_SESSION)),
                &body,
                RouteKind::Anthropic,
            )
            .await;

            assert_eq!(status, 200);
            let sent = requests_to(&copilot, MESSAGES_ENDPOINT).await;
            assert_eq!(sent.len(), 2);
            assert!(sent_json(&sent[0]).get("context_management").is_some());
            let plans = due_pings(&copilot).await;
            assert_eq!(plans.len(), 1);
            let kept: Value = serde_json::from_slice(&plans[0].body).unwrap();
            assert!(kept.get("context_management").is_none());
            assert_eq!(kept["model"], sent_json(&sent[1])["model"]);
        }

        #[tokio::test]
        async fn keep_warm_ping_replays_the_stored_body_and_records_a_keep_warm_row() {
            let dir = tempfile::tempdir().unwrap();
            let db = dir.path().join("hub.db");
            let copilot = copilot_with_store(Some(
                Store::open("sqlite", Some(db.to_str().unwrap())).unwrap(),
            ))
            .await;
            mount_cached_native_reply(&copilot).await;
            let body = anthropic_body(NATIVE_ID, false);
            let (status, _) = send(
                &copilot,
                &with_caller_version(with_session(CLAUDE_SESSION)),
                &body,
                RouteKind::Anthropic,
            )
            .await;
            assert_eq!(status, 200);
            let plan = due_pings(&copilot).await.into_iter().next().unwrap();

            send_keep_warm_ping(&copilot.state, plan).await;

            let sent = requests_to(&copilot, MESSAGES_ENDPOINT).await;
            assert_eq!(sent.len(), 2);
            assert_eq!(sent[1].headers.get("x-initiator").unwrap(), "agent");
            let mut expected = body.clone();
            expected["model"] = json!(NATIVE_UPSTREAM_ID);
            expected["stream"] = json!(false);
            expected["max_tokens"] = json!(1);
            expected["thinking"] = json!({"type": "adaptive"});
            expected["output_config"] = json!({"effort": "low"});
            expected["messages"] = json!([{"role": "user", "content": [
                {"type": "text", "text": "hi", "cache_control": {"type": "ephemeral"}}
            ]}]);
            assert_eq!(sent_json(&sent[1]), expected);
            assert_eq!(copilot.state.keep_warm().ping_totals().0, 1);
            let keep_warm_rows = count_until(
                &db,
                "SELECT COUNT(*) FROM requests WHERE client = 'llm-hub/keep-warm'",
                1,
            )
            .await;
            assert_eq!(keep_warm_rows, 1);
        }

        #[tokio::test]
        async fn keep_warm_ping_drops_fields_the_upstream_rejects() {
            let copilot = copilot().await;
            mount_cached_native_reply(&copilot).await;
            let mut body = anthropic_body(NATIVE_ID, false);
            body["context_management"] = json!({"edits": []});
            let (status, _) = send(
                &copilot,
                &with_caller_version(with_session(CLAUDE_SESSION)),
                &body,
                RouteKind::Anthropic,
            )
            .await;
            assert_eq!(status, 200);
            copilot.state.learn_unsupported_body_fields(
                PROFILE,
                &[BodyField::TopLevel("context_management".to_string())],
            );
            let plan = due_pings(&copilot).await.into_iter().next().unwrap();

            send_keep_warm_ping(&copilot.state, plan).await;

            let sent = requests_to(&copilot, MESSAGES_ENDPOINT).await;
            assert_eq!(sent.len(), 2);
            assert!(sent_json(&sent[1]).get("context_management").is_none());
        }

        #[tokio::test]
        async fn keep_warm_ping_sends_the_client_anthropic_beta() {
            let copilot = copilot().await;
            mount_cached_native_reply(&copilot).await;
            let mut headers = with_caller_version(with_session(CLAUDE_SESSION));
            headers.insert(
                HEADER_ANTHROPIC_BETA,
                HeaderValue::from_static("demo-beta-2025-01-01"),
            );
            let (status, _) = send(
                &copilot,
                &headers,
                &anthropic_body(NATIVE_ID, false),
                RouteKind::Anthropic,
            )
            .await;
            assert_eq!(status, 200);
            let plan = due_pings(&copilot).await.into_iter().next().unwrap();

            send_keep_warm_ping(&copilot.state, plan).await;

            let sent = requests_to(&copilot, MESSAGES_ENDPOINT).await;
            assert_eq!(sent.len(), 2);
            assert_eq!(
                sent[1].headers.get(HEADER_ANTHROPIC_BETA).unwrap(),
                "demo-beta-2025-01-01"
            );
        }

        #[tokio::test]
        async fn failed_keep_warm_ping_drops_its_stream() {
            let copilot = copilot().await;
            Mock::given(method("POST"))
                .and(path(MESSAGES_ENDPOINT))
                .respond_with(
                    ResponseTemplate::new(200)
                        .set_body_raw(CACHED_NATIVE_REPLY.as_bytes(), "application/json"),
                )
                .up_to_n_times(1)
                .mount(&copilot.upstream)
                .await;
            Mock::given(method("POST"))
                .and(path(MESSAGES_ENDPOINT))
                .respond_with(ResponseTemplate::new(500).set_body_raw("overloaded", "text/plain"))
                .mount(&copilot.upstream)
                .await;
            let body = anthropic_body(NATIVE_ID, false);
            let (status, _) = send(
                &copilot,
                &with_caller_version(with_session(CLAUDE_SESSION)),
                &body,
                RouteKind::Anthropic,
            )
            .await;
            assert_eq!(status, 200);
            let plan = due_pings(&copilot).await.into_iter().next().unwrap();

            send_keep_warm_ping(&copilot.state, plan).await;

            let now = std::time::Instant::now() + crate::consts::KEEP_WARM_PING_INTERVAL * 2;
            assert!(
                copilot
                    .state
                    .keep_warm()
                    .take_due(now, keep_warm_cap())
                    .is_empty()
            );
            assert_eq!(copilot.state.keep_warm().ping_totals().0, 1);
        }

        const SSE_REPLY: &str = "event: message_stop\ndata: {\"type\":\"message_stop\"}\n\n";

        /// Reads one count from the sqlite file, retrying while the stream-end task writes.
        async fn count_until(db: &std::path::Path, sql: &str, expected: i64) -> i64 {
            let conn = rusqlite::Connection::open(db).unwrap();
            conn.busy_timeout(Duration::from_secs(1)).unwrap();
            let mut count = 0;
            for _ in 0..200 {
                count = conn.query_row(sql, [], |row| row.get(0)).unwrap();
                if count == expected {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            count
        }

        #[tokio::test]
        async fn anthropic_sse_request_writes_one_shape_row() {
            let dir = tempfile::tempdir().unwrap();
            let db = dir.path().join("hub.db");
            let copilot = copilot_with_store(Some(
                Store::open("sqlite", Some(db.to_str().unwrap())).unwrap(),
            ))
            .await;
            Mock::given(method("POST"))
                .and(path(MESSAGES_ENDPOINT))
                .respond_with(
                    ResponseTemplate::new(200)
                        .set_body_raw(SSE_REPLY.as_bytes(), "text/event-stream"),
                )
                .mount(&copilot.upstream)
                .await;

            let (status, _) = send(
                &copilot,
                &with_caller_version(client_headers()),
                &anthropic_body(NATIVE_ID, true),
                RouteKind::Anthropic,
            )
            .await;

            assert_eq!(status, 200);
            assert_eq!(
                count_until(&db, "SELECT COUNT(*) FROM request_shapes", 1).await,
                1
            );
            assert_eq!(
                count_until(
                    &db,
                    "SELECT COUNT(*) FROM request_shapes s JOIN requests r ON r.id = s.request_id",
                    1,
                )
                .await,
                1
            );
            let conn = rusqlite::Connection::open(&db).unwrap();
            let (messages, turn_start): (i64, i64) = conn
                .query_row(
                    "SELECT messages, turn_start FROM request_shapes",
                    [],
                    |row| Ok((row.get(0)?, row.get(1)?)),
                )
                .unwrap();
            assert_eq!((messages, turn_start), (1, 1));
        }

        #[tokio::test]
        async fn chat_completion_request_writes_one_shape_row() {
            let dir = tempfile::tempdir().unwrap();
            let db = dir.path().join("hub.db");
            let copilot = copilot_with_store(Some(
                Store::open("sqlite", Some(db.to_str().unwrap())).unwrap(),
            ))
            .await;
            Mock::given(method("POST"))
                .and(path(UPSTREAM_CHAT_PATH))
                .respond_with(chat_completion())
                .mount(&copilot.upstream)
                .await;
            let body = json!({
                "model": format!("{PROFILE}/{PLAIN_ID}"),
                "messages": [
                    {"role": "system", "content": "abcd"},
                    {"role": "user", "content": "hi"},
                ],
                "tools": [{"type": "function", "function": {"name": "bash", "parameters": {}}}],
            });

            let (status, _) = send(&copilot, &client_headers(), &body, RouteKind::OpenAi).await;

            assert_eq!(status, 200);
            assert_eq!(
                count_until(
                    &db,
                    "SELECT COUNT(*) FROM request_shapes s JOIN requests r ON r.id = s.request_id",
                    1,
                )
                .await,
                1
            );
            let conn = rusqlite::Connection::open(&db).unwrap();
            let row: (i64, i64, i64, i64) = conn
                .query_row(
                    "SELECT messages, turn_start, system_chars, tool_count FROM request_shapes",
                    [],
                    |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
                )
                .unwrap();
            assert_eq!(row, (1, 1, 4, 1));
            let sql = "SELECT response_evidence FROM request_shapes";
            let raw: String = conn.query_row(sql, [], |r| r.get(0)).unwrap();
            let evidence: Value = serde_json::from_str(&raw).unwrap();
            assert_eq!(evidence["billing_quota"], "premium_interactions");
            assert!(evidence["price_card"]["input_usd_per_1m"].is_number());
            assert_eq!(evidence["upstream_endpoint"], UPSTREAM_CHAT_PATH);
            assert_eq!(evidence["azure_tools_need_responses"], false);
            assert!(!raw.contains("abcd"));
        }

        #[tokio::test]
        async fn pinned_request_records_routed_by_pinned() {
            let dir = tempfile::tempdir().unwrap();
            let db = dir.path().join("hub.db");
            let copilot = copilot_with_store(Some(
                Store::open("sqlite", Some(db.to_str().unwrap())).unwrap(),
            ))
            .await;
            Mock::given(method("POST"))
                .and(path(UPSTREAM_CHAT_PATH))
                .respond_with(chat_completion())
                .mount(&copilot.upstream)
                .await;
            let body = json!({
                "model": format!("{PROFILE}/{PLAIN_ID}"),
                "messages": [{"role": "user", "content": "hi"}],
            });

            let (status, _) = send(&copilot, &client_headers(), &body, RouteKind::OpenAi).await;

            assert_eq!(status, 200);
            assert_eq!(
                count_until(
                    &db,
                    "SELECT COUNT(*) FROM requests WHERE routed_by = 'pinned'",
                    1
                )
                .await,
                1
            );
        }

        #[tokio::test]
        async fn native_attempt_sends_the_default_version_when_the_caller_sent_none() {
            let copilot = copilot().await;
            Mock::given(method("POST"))
                .and(path(MESSAGES_ENDPOINT))
                .respond_with(ResponseTemplate::new(200).set_body_json(json!({})))
                .mount(&copilot.upstream)
                .await;

            send(
                &copilot,
                &client_headers(),
                &anthropic_body(NATIVE_ID, false),
                RouteKind::Anthropic,
            )
            .await;

            let sent = requests_to(&copilot, MESSAGES_ENDPOINT).await;
            assert_eq!(
                sent[0].headers.get(HEADER_ANTHROPIC_VERSION).unwrap(),
                DEFAULT_ANTHROPIC_VERSION
            );
        }

        #[tokio::test]
        async fn native_stream_passes_through_untouched() {
            let copilot = copilot().await;
            let frames = "event: message_start\ndata: {\"type\":\"message_start\"}\n\nevent: message_stop\ndata: {\"type\":\"message_stop\"}\n\n";
            Mock::given(method("POST"))
                .and(path(MESSAGES_ENDPOINT))
                .respond_with(
                    ResponseTemplate::new(200).set_body_raw(frames.as_bytes(), "text/event-stream"),
                )
                .mount(&copilot.upstream)
                .await;

            let (status, bytes) = send(
                &copilot,
                &client_headers(),
                &anthropic_body(NATIVE_ID, true),
                RouteKind::Anthropic,
            )
            .await;

            assert_eq!(status, 200);
            assert_eq!(bytes, frames.as_bytes());
            let sent = sent_json(&requests_to(&copilot, MESSAGES_ENDPOINT).await[0]);
            assert!(sent.get("stream_options").is_none(), "{sent}");
        }

        fn prompt_too_long() -> ResponseTemplate {
            let error = json!({"error": {
                "code": "model_max_prompt_tokens_exceeded",
                "message": "prompt is too long: 1200000 tokens > 900000 maximum",
            }});
            ResponseTemplate::new(400).set_body_json(error)
        }

        fn learned_limit(copilot: &Copilot, upstream_id: &str) -> Option<u64> {
            let limits = copilot.state.model_limits().for_profile(PROFILE);
            limits.get(upstream_id).map(|entry| entry.limit)
        }

        #[tokio::test]
        async fn native_prompt_too_long_rejection_teaches_the_limit() {
            let copilot = copilot().await;
            Mock::given(method("POST"))
                .and(path(MESSAGES_ENDPOINT))
                .respond_with(prompt_too_long())
                .mount(&copilot.upstream)
                .await;

            let (status, _) = send(
                &copilot,
                &client_headers(),
                &anthropic_body(NATIVE_ID, true),
                RouteKind::Anthropic,
            )
            .await;

            assert_eq!(status, 400);
            // The streamed path learns in its stats task, after the body ends.
            for _ in 0..100 {
                if learned_limit(&copilot, NATIVE_UPSTREAM_ID).is_some() {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            assert_eq!(learned_limit(&copilot, NATIVE_UPSTREAM_ID), Some(900_000));
        }

        #[tokio::test]
        async fn chat_completions_rejection_keeps_the_claude_seed() {
            const SEEDED_ID: &str = "claude-opus-5.5";
            let copilot = copilot().await;
            Mock::given(method("POST"))
                .and(path(UPSTREAM_CHAT_PATH))
                .respond_with(prompt_too_long())
                .mount(&copilot.upstream)
                .await;

            // Off the catalog, so it is translated to `/chat/completions`.
            let (status, _) = send(
                &copilot,
                &client_headers(),
                &anthropic_body(SEEDED_ID, false),
                RouteKind::Anthropic,
            )
            .await;

            assert_eq!(status, 400);
            assert_eq!(requests_to(&copilot, UPSTREAM_CHAT_PATH).await.len(), 1);
            assert_eq!(learned_limit(&copilot, SEEDED_ID), Some(1_000_000));
        }

        #[tokio::test]
        async fn responses_rejection_teaches_a_non_claude_limit() {
            let copilot = copilot().await;
            Mock::given(method("POST"))
                .and(path(RESPONSES_ENDPOINT))
                .respond_with(prompt_too_long())
                .mount(&copilot.upstream)
                .await;
            let body = json!({"model": format!("{PROFILE}/{PLAIN_ID}"), "input": "hi"});

            let response = attempt_loop(
                &copilot.state,
                Method::POST,
                "/v1/responses",
                &client_headers(),
                Bytes::from(body.to_string()),
                RouteKind::OpenAi,
            )
            .await
            .unwrap();
            let status = response.status().as_u16();
            axum::body::to_bytes(response.into_body(), usize::MAX)
                .await
                .unwrap();

            assert_eq!(status, 400);
            // The streamed path learns in its stats task, after the body ends.
            for _ in 0..100 {
                if learned_limit(&copilot, PLAIN_ID).is_some() {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            assert_eq!(learned_limit(&copilot, PLAIN_ID), Some(900_000));
        }

        #[tokio::test]
        async fn native_error_body_is_forwarded_unmodified() {
            let copilot = copilot().await;
            let error = r#"{"type":"error","error":{"type":"invalid_request_error","message":"thinking is not supported"}}"#;
            Mock::given(method("POST"))
                .and(path(MESSAGES_ENDPOINT))
                .respond_with(
                    ResponseTemplate::new(400).set_body_raw(error.as_bytes(), "application/json"),
                )
                .mount(&copilot.upstream)
                .await;

            let (status, bytes) = send(
                &copilot,
                &client_headers(),
                &anthropic_body(NATIVE_ID, false),
                RouteKind::Anthropic,
            )
            .await;

            assert_eq!(status, 400);
            assert_eq!(bytes, error.as_bytes());
        }

        fn extra_input(path: &str) -> ResponseTemplate {
            let message = format!("{path}: Extra inputs are not permitted");
            ResponseTemplate::new(400).set_body_json(json!({
                "type": "error",
                "error": {"type": "invalid_request_error", "message": message},
            }))
        }

        fn has_context_management(request: &Request) -> bool {
            sent_json(request).get("context_management").is_some()
        }

        fn has_output_config(request: &Request) -> bool {
            sent_json(request)["messages"]
                .as_array()
                .is_some_and(|messages| messages.iter().any(|m| m.get("output_config").is_some()))
        }

        async fn mount_native_ok(copilot: &Copilot) {
            Mock::given(method("POST"))
                .and(path(MESSAGES_ENDPOINT))
                .respond_with(ResponseTemplate::new(200).set_body_json(json!({})))
                .with_priority(10)
                .mount(&copilot.upstream)
                .await;
        }

        #[tokio::test]
        async fn rejected_top_level_field_is_learned_retried_and_never_sent_again() {
            let copilot = copilot().await;
            Mock::given(method("POST"))
                .and(path(MESSAGES_ENDPOINT))
                .and(has_context_management)
                .respond_with(extra_input("context_management"))
                .with_priority(1)
                .mount(&copilot.upstream)
                .await;
            mount_native_ok(&copilot).await;
            let mut body = anthropic_body(NATIVE_ID, false);
            body["context_management"] = json!({"edits": []});

            let (first, _) = send(&copilot, &client_headers(), &body, RouteKind::Anthropic).await;
            let (second, _) = send(&copilot, &client_headers(), &body, RouteKind::Anthropic).await;

            assert_eq!((first, second), (200, 200));
            let sent = requests_to(&copilot, MESSAGES_ENDPOINT).await;
            let carried: Vec<bool> = sent.iter().map(has_context_management).collect();
            assert_eq!(carried, [true, false, false]);
            assert_eq!(
                *copilot.state.unsupported_body_fields(PROFILE),
                [BodyField::TopLevel("context_management".to_string())]
            );
        }

        fn asks_for_compression(request: &Request) -> bool {
            header(&request.headers, "accept-encoding").is_some_and(|value| value != "identity")
        }

        #[tokio::test]
        async fn rejection_is_read_when_the_caller_accepts_gzip_and_it_arrives_chunked() {
            let copilot = copilot().await;
            // Copilot compresses whenever the request allows it; the hub cannot decode that.
            Mock::given(method("POST"))
                .and(path(MESSAGES_ENDPOINT))
                .and(has_context_management)
                .and(asks_for_compression)
                .respond_with(
                    extra_input("context_management").insert_header("content-encoding", "gzip"),
                )
                .with_priority(1)
                .mount(&copilot.upstream)
                .await;
            Mock::given(method("POST"))
                .and(path(MESSAGES_ENDPOINT))
                .and(has_context_management)
                .respond_with(
                    extra_input("context_management").insert_header("transfer-encoding", "chunked"),
                )
                .with_priority(2)
                .mount(&copilot.upstream)
                .await;
            mount_native_ok(&copilot).await;
            let mut headers = client_headers();
            headers.insert("accept-encoding", HeaderValue::from_static("gzip, br"));
            let mut body = anthropic_body(NATIVE_ID, false);
            body["context_management"] = json!({"edits": []});

            let (status, _) = send(&copilot, &headers, &body, RouteKind::Anthropic).await;

            assert_eq!(status, 200);
            let sent = requests_to(&copilot, MESSAGES_ENDPOINT).await;
            let carried: Vec<bool> = sent.iter().map(has_context_management).collect();
            assert_eq!(carried, [true, false]);
            assert_eq!(
                header(&sent[0].headers, "accept-encoding"),
                Some("identity")
            );
            assert_eq!(
                *copilot.state.unsupported_body_fields(PROFILE),
                [BodyField::TopLevel("context_management".to_string())]
            );
        }

        #[tokio::test]
        async fn rejected_message_field_is_stripped_from_every_message() {
            let copilot = copilot().await;
            Mock::given(method("POST"))
                .and(path(MESSAGES_ENDPOINT))
                .and(has_output_config)
                .respond_with(extra_input("messages.1.output_config"))
                .with_priority(1)
                .mount(&copilot.upstream)
                .await;
            mount_native_ok(&copilot).await;
            let mut body = anthropic_body(NATIVE_ID, false);
            body["messages"] = json!([
                {"role": "user", "content": "hi", "output_config": {}},
                {"role": "assistant", "content": "yo", "output_config": {}},
            ]);

            let (status, _) = send(&copilot, &client_headers(), &body, RouteKind::Anthropic).await;

            assert_eq!(status, 200);
            let sent = requests_to(&copilot, MESSAGES_ENDPOINT).await;
            assert_eq!(sent.len(), 2);
            assert!(!has_output_config(&sent[1]), "{}", sent_json(&sent[1]));
            assert_eq!(sent_json(&sent[1])["messages"].as_array().unwrap().len(), 2);
        }

        #[tokio::test]
        async fn unrelated_native_400_is_neither_retried_nor_learned() {
            let copilot = copilot().await;
            let error = r#"{"type":"error","error":{"type":"invalid_request_error","message":"max_tokens: Field required"}}"#;
            Mock::given(method("POST"))
                .and(path(MESSAGES_ENDPOINT))
                .respond_with(
                    ResponseTemplate::new(400).set_body_raw(error.as_bytes(), "application/json"),
                )
                .mount(&copilot.upstream)
                .await;

            let (status, bytes) = send(
                &copilot,
                &client_headers(),
                &anthropic_body(NATIVE_ID, false),
                RouteKind::Anthropic,
            )
            .await;

            assert_eq!(status, 400);
            assert_eq!(bytes, error.as_bytes());
            assert_eq!(requests_to(&copilot, MESSAGES_ENDPOINT).await.len(), 1);
            assert!(copilot.state.unsupported_body_fields(PROFILE).is_empty());
        }

        const TOOL_SEARCH_BETA: &str = "tool-search-tool-2025-10-19";

        fn sends_tool_search_beta(request: &Request) -> bool {
            header(&request.headers, HEADER_ANTHROPIC_BETA)
                .is_some_and(|value| value.contains(TOOL_SEARCH_BETA))
        }

        #[tokio::test]
        async fn rejected_beta_is_learned_retried_and_never_sent_again() {
            let copilot = copilot().await;
            let message = format!("unsupported beta header(s): {TOOL_SEARCH_BETA}");
            Mock::given(method("POST"))
                .and(path(MESSAGES_ENDPOINT))
                .and(sends_tool_search_beta)
                .respond_with(ResponseTemplate::new(400).set_body_json(json!({
                    "error": {"message": message, "code": "invalid_request_body"},
                })))
                .with_priority(1)
                .mount(&copilot.upstream)
                .await;
            mount_native_ok(&copilot).await;
            let mut headers = client_headers();
            headers.insert(
                HEADER_ANTHROPIC_BETA,
                HeaderValue::from_str(&format!("claude-code-20250219,{TOOL_SEARCH_BETA}")).unwrap(),
            );
            let body = anthropic_body(NATIVE_ID, false);

            let (first, _) = send(&copilot, &headers, &body, RouteKind::Anthropic).await;
            let (second, _) = send(&copilot, &headers, &body, RouteKind::Anthropic).await;

            assert_eq!((first, second), (200, 200));
            let sent = requests_to(&copilot, MESSAGES_ENDPOINT).await;
            let betas: Vec<Option<&str>> = sent
                .iter()
                .map(|request| header(&request.headers, HEADER_ANTHROPIC_BETA))
                .collect();
            assert_eq!(
                betas,
                [
                    Some("claude-code-20250219,tool-search-tool-2025-10-19"),
                    Some("claude-code-20250219"),
                    Some("claude-code-20250219"),
                ]
            );
        }

        fn with_beta(mut headers: HeaderMap) -> HeaderMap {
            headers.insert(
                HEADER_ANTHROPIC_BETA,
                HeaderValue::from_static("context-management-2025-06-27"),
            );
            headers
        }

        #[tokio::test]
        async fn anthropic_beta_reaches_native_attempts_only() {
            let copilot = copilot().await;
            mount_native_ok(&copilot).await;
            Mock::given(method("POST"))
                .and(path(UPSTREAM_CHAT_PATH))
                .respond_with(chat_completion())
                .mount(&copilot.upstream)
                .await;
            let headers = with_beta(client_headers());

            send(
                &copilot,
                &headers,
                &anthropic_body(NATIVE_ID, false),
                RouteKind::Anthropic,
            )
            .await;
            send(
                &copilot,
                &headers,
                &anthropic_body(TRANSLATED_ID, false),
                RouteKind::Anthropic,
            )
            .await;

            let native = requests_to(&copilot, MESSAGES_ENDPOINT).await;
            assert_eq!(
                native[0].headers.get(HEADER_ANTHROPIC_BETA).unwrap(),
                "context-management-2025-06-27"
            );
            let translated = requests_to(&copilot, UPSTREAM_CHAT_PATH).await;
            assert!(translated[0].headers.get(HEADER_ANTHROPIC_BETA).is_none());
        }

        #[tokio::test]
        async fn anthropic_beta_reaches_native_count_tokens() {
            let copilot = copilot().await;
            Mock::given(method("POST"))
                .and(path(NATIVE_COUNT_TOKENS_PATH))
                .respond_with(ResponseTemplate::new(200).set_body_json(json!({"input_tokens": 3})))
                .mount(&copilot.upstream)
                .await;

            let response = attempt_loop(
                &copilot.state,
                Method::POST,
                NATIVE_COUNT_TOKENS_PATH,
                &with_beta(client_headers()),
                Bytes::from(anthropic_body(NATIVE_ID, false).to_string()),
                RouteKind::OpenAi,
            )
            .await
            .unwrap();

            assert_eq!(response.status(), 200);
            let sent = requests_to(&copilot, NATIVE_COUNT_TOKENS_PATH).await;
            assert_eq!(
                sent[0].headers.get(HEADER_ANTHROPIC_BETA).unwrap(),
                "context-management-2025-06-27"
            );
        }

        #[tokio::test]
        async fn count_tokens_on_a_model_without_the_route_is_answered_locally() {
            let copilot = copilot().await;

            let response = attempt_loop(
                &copilot.state,
                Method::POST,
                NATIVE_COUNT_TOKENS_PATH,
                &client_headers(),
                Bytes::from(anthropic_body(TRANSLATED_ID, false).to_string()),
                RouteKind::OpenAi,
            )
            .await
            .unwrap();

            assert_eq!(response.status(), 200);
            let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
                .await
                .unwrap();
            let reply: Value = serde_json::from_slice(&bytes).unwrap();
            assert!(reply["input_tokens"].is_u64());
            assert!(
                requests_to(&copilot, NATIVE_COUNT_TOKENS_PATH)
                    .await
                    .is_empty()
            );
        }

        #[tokio::test]
        async fn claude_model_without_native_messages_is_translated_to_chat_completions() {
            let copilot = copilot().await;
            Mock::given(method("POST"))
                .and(path(UPSTREAM_CHAT_PATH))
                .respond_with(chat_completion())
                .mount(&copilot.upstream)
                .await;

            let (status, bytes) = send(
                &copilot,
                &client_headers(),
                &anthropic_body(TRANSLATED_ID, false),
                RouteKind::Anthropic,
            )
            .await;

            assert_eq!(status, 200);
            let reply: Value = serde_json::from_slice(&bytes).unwrap();
            assert_eq!(reply["type"], "message", "{reply}");
            let sent = requests_to(&copilot, UPSTREAM_CHAT_PATH).await;
            assert_eq!(sent_json(&sent[0])["model"], TRANSLATED_UPSTREAM_ID);
            assert!(requests_to(&copilot, MESSAGES_ENDPOINT).await.is_empty());
        }

        #[tokio::test]
        async fn openai_route_sends_the_dashed_id_dotted_and_unknown_ids_unchanged() {
            let copilot = copilot().await;
            Mock::given(method("POST"))
                .and(path(UPSTREAM_CHAT_PATH))
                .respond_with(chat_completion())
                .mount(&copilot.upstream)
                .await;
            let chat = |model: &str| {
                json!({
                    "model": format!("{PROFILE}/{model}"),
                    "messages": [{"role": "user", "content": "hi"}],
                })
            };

            send(
                &copilot,
                &client_headers(),
                &chat(NATIVE_ID),
                RouteKind::OpenAi,
            )
            .await;
            send(
                &copilot,
                &client_headers(),
                &chat(NATIVE_UPSTREAM_ID),
                RouteKind::OpenAi,
            )
            .await;

            let models: Vec<Value> = requests_to(&copilot, UPSTREAM_CHAT_PATH)
                .await
                .iter()
                .map(|request| sent_json(request)["model"].clone())
                .collect();
            assert_eq!(
                models,
                vec![json!(NATIVE_UPSTREAM_ID), json!(NATIVE_UPSTREAM_ID)]
            );
        }

        fn chat_body(model: &str, stream: bool) -> Value {
            json!({
                "model": format!("{PROFILE}/{model}"),
                "stream": stream,
                "messages": [{"role": "user", "content": "hi"}],
            })
        }

        fn anthropic_shaped_reply() -> ResponseTemplate {
            ResponseTemplate::new(200).set_body_json(json!({
                "id": "msg_1",
                "type": "message",
                "role": "assistant",
                "model": NATIVE_UPSTREAM_ID,
                "content": [{"type": "text", "text": "native"}],
                "stop_reason": "end_turn",
                "usage": {"input_tokens": 3, "output_tokens": 1},
            }))
        }

        #[tokio::test]
        async fn openai_route_repairs_an_anthropic_shaped_claude_reply() {
            let copilot = copilot().await;
            Mock::given(method("POST"))
                .and(path(UPSTREAM_CHAT_PATH))
                .respond_with(anthropic_shaped_reply())
                .mount(&copilot.upstream)
                .await;

            let (status, bytes) = send(
                &copilot,
                &client_headers(),
                &chat_body(NATIVE_ID, false),
                RouteKind::OpenAi,
            )
            .await;

            assert_eq!(status, 200);
            let reply: Value = serde_json::from_slice(&bytes).unwrap();
            assert_eq!(reply["object"], "chat.completion", "{reply}");
            assert_eq!(reply["choices"][0]["message"]["content"], "native");
            assert_eq!(reply["choices"][0]["finish_reason"], "stop");
            assert_eq!(reply["usage"]["prompt_tokens"], 3);
            let sent = requests_to(&copilot, UPSTREAM_CHAT_PATH).await;
            assert_eq!(
                header(&sent[0].headers, "accept-encoding"),
                Some("identity")
            );
        }

        #[tokio::test]
        async fn openai_route_repairs_an_anthropic_shaped_claude_stream() {
            let copilot = copilot().await;
            let events = [
                r#"{"type":"message_start","message":{"id":"msg_1","model":"claude-opus-4.5","usage":{"input_tokens":3}}}"#,
                r#"{"type":"content_block_start","index":0,"content_block":{"type":"text","text":""}}"#,
                r#"{"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"native"}}"#,
                r#"{"type":"message_delta","delta":{"stop_reason":"end_turn"},"usage":{"output_tokens":1}}"#,
                r#"{"type":"message_stop"}"#,
            ];
            let sse = events
                .map(|data| format!("event: x\ndata: {data}\n\n"))
                .concat();
            Mock::given(method("POST"))
                .and(path(UPSTREAM_CHAT_PATH))
                .respond_with(ResponseTemplate::new(200).set_body_raw(sse, "text/event-stream"))
                .mount(&copilot.upstream)
                .await;

            let (status, bytes) = send(
                &copilot,
                &client_headers(),
                &chat_body(NATIVE_ID, true),
                RouteKind::OpenAi,
            )
            .await;

            assert_eq!(status, 200);
            let text = String::from_utf8(bytes.to_vec()).unwrap();
            let chunks: Vec<&str> = text
                .split("\n\n")
                .filter_map(|frame| frame.strip_prefix("data: "))
                .collect();
            assert_eq!(chunks.last(), Some(&"[DONE]"), "{text}");
            let content: Value = serde_json::from_str(chunks[1]).unwrap();
            assert_eq!(content["object"], "chat.completion.chunk");
            assert_eq!(content["choices"][0]["delta"]["content"], "native");
            let finish: Value = serde_json::from_str(chunks[2]).unwrap();
            assert_eq!(finish["choices"][0]["finish_reason"], "stop");
        }

        #[tokio::test]
        async fn anthropic_route_reads_an_anthropic_shaped_translated_reply() {
            let copilot = copilot().await;
            Mock::given(method("POST"))
                .and(path(UPSTREAM_CHAT_PATH))
                .respond_with(anthropic_shaped_reply())
                .mount(&copilot.upstream)
                .await;

            let (status, bytes) = send(
                &copilot,
                &client_headers(),
                &anthropic_body(TRANSLATED_ID, false),
                RouteKind::Anthropic,
            )
            .await;

            assert_eq!(status, 200);
            let reply: Value = serde_json::from_slice(&bytes).unwrap();
            assert_eq!(reply["content"][0]["text"], "native", "{reply}");
        }

        #[tokio::test]
        async fn non_claude_reply_is_never_repaired() {
            let copilot = copilot().await;
            Mock::given(method("POST"))
                .and(path(UPSTREAM_CHAT_PATH))
                .respond_with(anthropic_shaped_reply())
                .mount(&copilot.upstream)
                .await;

            let (_, bytes) = send(
                &copilot,
                &client_headers(),
                &chat_body(PLAIN_ID, false),
                RouteKind::OpenAi,
            )
            .await;

            let reply: Value = serde_json::from_slice(&bytes).unwrap();
            assert_eq!(reply["type"], "message", "{reply}");
            assert!(reply.get("choices").is_none());
        }

        async fn send_responses(copilot: &Copilot, stream: bool) -> String {
            let body = json!({
                "model": format!("{PROFILE}/{PLAIN_ID}"),
                "stream": stream,
                "input": "hi",
            });
            let response = attempt_loop(
                &copilot.state,
                Method::POST,
                "/v1/responses",
                &client_headers(),
                Bytes::from(body.to_string()),
                RouteKind::OpenAi,
            )
            .await
            .unwrap();
            let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
                .await
                .unwrap();
            String::from_utf8(bytes.to_vec()).unwrap()
        }

        fn responses_stream_with_drifting_ids() -> String {
            [
                json!({"type": "response.output_item.added", "output_index": 0, "item": {"id": "rs_a", "type": "reasoning"}}),
                json!({"type": "response.output_item.added", "output_index": 1, "item": {"id": "msg_a", "type": "message"}}),
                json!({"type": "response.output_text.delta", "output_index": 1, "item_id": "msg_b", "delta": "hi"}),
                json!({"type": "response.output_text.delta", "output_index": 1, "item_id": "msg_c", "delta": "!"}),
                json!({"type": "response.output_item.done", "output_index": 1, "item": {"id": "msg_d", "type": "message"}}),
                json!({"type": "response.output_item.done", "output_index": 0, "item": {"id": "rs_b", "type": "reasoning"}}),
            ]
            .map(|event| format!("event: {}\ndata: {event}\n\n", event["type"].as_str().unwrap()))
            .concat()
        }

        #[tokio::test]
        async fn copilot_responses_stream_keeps_one_item_id_per_output_index() {
            let copilot = copilot().await;
            Mock::given(method("POST"))
                .and(path("/responses"))
                .respond_with(
                    ResponseTemplate::new(200)
                        .set_body_raw(responses_stream_with_drifting_ids(), "text/event-stream"),
                )
                .mount(&copilot.upstream)
                .await;

            let text = send_responses(&copilot, true).await;

            let events: Vec<Value> = text
                .split("\n\n")
                .filter_map(|frame| frame.lines().find_map(|line| line.strip_prefix("data: ")))
                .map(|data| serde_json::from_str(data).unwrap())
                .collect();
            let ids: Vec<&str> = events
                .iter()
                .map(|event| {
                    event["item_id"]
                        .as_str()
                        .or_else(|| event["item"]["id"].as_str())
                        .unwrap()
                })
                .collect();
            assert_eq!(
                ids,
                ["rs_a", "msg_a", "msg_a", "msg_a", "msg_a", "rs_a"],
                "{text}"
            );
            assert_eq!(events[3]["delta"], "!");
            let sent = requests_to(&copilot, "/responses").await;
            assert_eq!(
                header(&sent[0].headers, "accept-encoding"),
                Some("identity")
            );
        }

        #[tokio::test]
        async fn non_streaming_copilot_responses_reply_is_left_alone() {
            let copilot = copilot().await;
            let reply = json!({"id": "resp_1", "output": [{"id": "msg_a", "type": "message"}]});
            Mock::given(method("POST"))
                .and(path("/responses"))
                .respond_with(ResponseTemplate::new(200).set_body_json(&reply))
                .mount(&copilot.upstream)
                .await;

            let text = send_responses(&copilot, false).await;

            assert_eq!(serde_json::from_str::<Value>(&text).unwrap(), reply);
            let sent = requests_to(&copilot, "/responses").await;
            assert_ne!(
                header(&sent[0].headers, "accept-encoding"),
                Some("identity")
            );
        }

        #[tokio::test]
        async fn native_429_falls_back_to_a_translated_attempt() {
            let copilot = copilot().await;
            Mock::given(method("POST"))
                .and(path(MESSAGES_ENDPOINT))
                .respond_with(ResponseTemplate::new(429).set_body_json(json!({
                    "type": "error",
                    "error": {"type": "rate_limit_error", "message": "slow down"},
                })))
                .mount(&copilot.upstream)
                .await;
            Mock::given(method("POST"))
                .and(path(UPSTREAM_CHAT_PATH))
                .respond_with(chat_completion())
                .mount(&copilot.upstream)
                .await;
            let mut headers = client_headers();
            headers.insert(
                HEADER_FALLBACKS,
                HeaderValue::from_str(&format!("{PROFILE}/{PLAIN_ID}")).unwrap(),
            );

            let (status, bytes) = send(
                &copilot,
                &headers,
                &anthropic_body(NATIVE_ID, false),
                RouteKind::Anthropic,
            )
            .await;

            assert_eq!(status, 200);
            let reply: Value = serde_json::from_slice(&bytes).unwrap();
            assert_eq!(reply["type"], "message", "{reply}");
            assert_eq!(reply["content"][0]["text"], "translated", "{reply}");
            assert_eq!(requests_to(&copilot, MESSAGES_ENDPOINT).await.len(), 1);
            let chat = requests_to(&copilot, UPSTREAM_CHAT_PATH).await;
            assert_eq!(sent_json(&chat[0])["model"], PLAIN_ID);
        }

        const AUTO_SESSION: &str = "auto-session";
        const RESPONSES_ONLY_ID: &str = "gpt-5.5";
        const CHAT_ONLY_ID: &str = "gemini-3-pro";

        /// Lists the catalog Auto routes over and answers `/auto` with `selected`.
        async fn mount_auto(copilot: &Copilot, selected: &str) {
            mount_auto_with_reason(copilot, selected, "test pick").await;
        }

        async fn mount_auto_with_reason(copilot: &Copilot, selected: &str, reason: &str) {
            copilot.state.set_copilot_catalog(
                PROFILE,
                vec![
                    json!({"id": NATIVE_UPSTREAM_ID, "supported_endpoints": ["/chat/completions", "/v1/messages"]}),
                    json!({"id": RESPONSES_ONLY_ID, "supported_endpoints": ["/responses"]}),
                    json!({"id": CHAT_ONLY_ID, "supported_endpoints": ["/chat/completions"]}),
                ],
            );
            Mock::given(method("POST"))
                .and(path("/auto"))
                .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                    "session_token": AUTO_SESSION,
                    "expires_at": u64::MAX / 2,
                    "selected_model": {"id": selected},
                    "selection_reason": reason,
                })))
                .expect(1)
                .mount(&copilot.upstream)
                .await;
        }

        fn session_tokens(request: &Request) -> Vec<String> {
            request
                .headers
                .get_all(HEADER_COPILOT_SESSION_TOKEN)
                .iter()
                .map(|value| value.to_str().unwrap().to_string())
                .collect()
        }

        #[tokio::test]
        async fn auto_on_v1_messages_sends_a_claude_model_natively_with_the_session_token() {
            let copilot = copilot().await;
            mount_auto(&copilot, NATIVE_UPSTREAM_ID).await;
            Mock::given(method("POST"))
                .and(path(MESSAGES_ENDPOINT))
                .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                    "id": "msg_1", "type": "message", "role": "assistant",
                    "content": [{"type": "text", "text": "native"}],
                    "usage": {"input_tokens": 3, "output_tokens": 1},
                })))
                .mount(&copilot.upstream)
                .await;

            let (status, _) = send(
                &copilot,
                &client_headers(),
                &anthropic_body(COPILOT_AUTO_MODEL, false),
                RouteKind::Anthropic,
            )
            .await;

            assert_eq!(status, 200);
            let sent = requests_to(&copilot, MESSAGES_ENDPOINT).await;
            assert_eq!(sent_json(&sent[0])["model"], NATIVE_UPSTREAM_ID);
            assert_eq!(session_tokens(&sent[0]), [AUTO_SESSION]);
        }

        #[tokio::test]
        async fn auto_on_v1_responses_sends_the_selected_model_with_the_session_token() {
            let copilot = copilot().await;
            mount_auto(&copilot, RESPONSES_ONLY_ID).await;
            Mock::given(method("POST"))
                .and(path(RESPONSES_ENDPOINT))
                .respond_with(ResponseTemplate::new(200).set_body_json(json!({"id": "resp_1"})))
                .mount(&copilot.upstream)
                .await;
            let body = json!({
                "model": format!("{PROFILE}/{COPILOT_AUTO_MODEL}"),
                "input": [{"role": "user", "content": [{"type": "input_text", "text": "hi"}]}],
            });

            let response = attempt_loop(
                &copilot.state,
                Method::POST,
                "/v1/responses",
                &client_headers(),
                Bytes::from(body.to_string()),
                RouteKind::OpenAi,
            )
            .await
            .unwrap();

            assert_eq!(response.status(), StatusCode::OK);
            let sent = requests_to(&copilot, RESPONSES_ENDPOINT).await;
            assert_eq!(sent_json(&sent[0])["model"], RESPONSES_ONLY_ID);
            assert_eq!(session_tokens(&sent[0]), [AUTO_SESSION]);
        }

        #[tokio::test]
        async fn non_auto_request_never_calls_auto_and_sends_no_session_token() {
            let copilot = copilot().await;
            Mock::given(method("POST"))
                .and(path("/auto"))
                .respond_with(ResponseTemplate::new(500))
                .expect(0)
                .mount(&copilot.upstream)
                .await;
            Mock::given(method("POST"))
                .and(path(UPSTREAM_CHAT_PATH))
                .respond_with(chat_completion())
                .mount(&copilot.upstream)
                .await;
            let body = json!({
                "model": format!("{PROFILE}/{PLAIN_ID}"),
                "messages": [{"role": "user", "content": "hi"}],
            });

            let headers =
                send_for_headers(&copilot, &client_headers(), &body, RouteKind::OpenAi).await;

            let sent = requests_to(&copilot, UPSTREAM_CHAT_PATH).await;
            assert_eq!(sent_json(&sent[0])["model"], PLAIN_ID);
            assert!(session_tokens(&sent[0]).is_empty());
            assert_eq!(
                header(&headers, HEADER_SERVED_MODEL),
                Some(format!("{PROFILE}/{PLAIN_ID}").as_str())
            );
            assert_eq!(header(&headers, HEADER_AUTO_PICK), None);
            assert_eq!(header(&headers, HEADER_AUTO_REASON), None);
            assert_eq!(header(&headers, HEADER_AUTO_TIER), None);
            assert!(
                copilot
                    .state
                    .copilot_auto()
                    .decisions()
                    .recent(None, 10)
                    .is_empty()
            );
        }

        async fn mount_native_reply(copilot: &Copilot) {
            Mock::given(method("POST"))
                .and(path(MESSAGES_ENDPOINT))
                .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                    "id": "msg_1", "type": "message", "role": "assistant",
                    "content": [{"type": "text", "text": "native"}],
                    "usage": {"input_tokens": 3, "output_tokens": 1},
                })))
                .mount(&copilot.upstream)
                .await;
        }

        fn with_session(session: &str) -> HeaderMap {
            let mut headers = client_headers();
            headers.insert(
                session_source::HEADER_CLAUDE_CODE_SESSION_ID,
                HeaderValue::from_str(session).unwrap(),
            );
            headers
        }

        #[tokio::test]
        async fn auto_response_names_the_swapped_model_and_auto_pick_and_records_the_session() {
            let copilot = copilot().await;
            mount_auto(&copilot, CHAT_ONLY_ID).await;
            mount_native_reply(&copilot).await;
            let session = "0f3c-session_1.a";

            let headers = send_for_headers(
                &copilot,
                &with_session(session),
                &anthropic_body(COPILOT_AUTO_MODEL, false),
                RouteKind::Anthropic,
            )
            .await;

            let served = format!("{PROFILE}/{NATIVE_ID}");
            let auto_pick = format!("{PROFILE}/{CHAT_ONLY_ID}");
            let reason = format!("Auto pick {CHAT_ONLY_ID} does not serve /v1/messages");
            assert_eq!(header(&headers, HEADER_SERVED_MODEL), Some(served.as_str()));
            assert_eq!(header(&headers, HEADER_AUTO_PICK), Some(auto_pick.as_str()));
            assert_eq!(header(&headers, HEADER_AUTO_REASON), Some(reason.as_str()));
            assert_eq!(header(&headers, HEADER_AUTO_TIER), Some("balance"));
            let decisions = copilot
                .state
                .copilot_auto()
                .decisions()
                .recent(Some(session), 1);
            assert_eq!(decisions.len(), 1);
            assert_eq!(decisions[0].tier, AutoTier::Balance);
            let decision = &decisions[0].decision;
            assert_eq!(decision.session.as_deref(), Some(session));
            assert_eq!(decision.profile, PROFILE);
            assert_eq!(decision.auto_pick, auto_pick);
            assert_eq!(decision.model, served);
            assert_eq!(decision.swap_reason.as_deref(), Some(reason.as_str()));
            assert_eq!(decision.selection_reason.as_deref(), Some("test pick"));
            assert_eq!(decision.turn, AutoTurn::Routed);
        }

        #[tokio::test]
        async fn copilot_auto_request_records_routed_by_copilot_auto() {
            let dir = tempfile::tempdir().unwrap();
            let db = dir.path().join("hub.db");
            let copilot = copilot_with_store(Some(
                Store::open("sqlite", Some(db.to_str().unwrap())).unwrap(),
            ))
            .await;
            mount_auto(&copilot, CHAT_ONLY_ID).await;
            mount_native_reply(&copilot).await;

            let _ = send_for_headers(
                &copilot,
                &with_session("routed-by-session"),
                &anthropic_body(COPILOT_AUTO_MODEL, false),
                RouteKind::Anthropic,
            )
            .await;

            assert_eq!(
                count_until(
                    &db,
                    "SELECT COUNT(*) FROM requests WHERE routed_by = 'copilot-auto'",
                    1
                )
                .await,
                1
            );
        }

        #[tokio::test]
        async fn auto_tier_model_routes_on_its_tier_and_names_it_in_header_and_log() {
            let copilot = copilot().await;
            mount_auto(&copilot, NATIVE_UPSTREAM_ID).await;
            mount_native_reply(&copilot).await;

            let headers = send_for_headers(
                &copilot,
                &client_headers(),
                &anthropic_body("auto-max", false),
                RouteKind::Anthropic,
            )
            .await;

            assert_eq!(header(&headers, HEADER_AUTO_TIER), Some("intelligence"));
            let auto = requests_to(&copilot, "/auto").await;
            assert_eq!(sent_json(&auto[0])["tier"], "intelligence");
            let sent = requests_to(&copilot, MESSAGES_ENDPOINT).await;
            assert_eq!(sent_json(&sent[0])["model"], NATIVE_UPSTREAM_ID);
            let decisions = copilot.state.copilot_auto().decisions().recent(None, 10);
            assert_eq!(decisions[0].tier, AutoTier::Intelligence);
        }

        /// Polls the selection log until it holds `count` events. A stream's end is recorded by the
        /// stats task, which can run after the body has been read.
        async fn selection_events(copilot: &Copilot, count: usize) -> Vec<SelectionEvent> {
            use crate::schemas::history_query::HistoryQuery;

            for _ in 0..200 {
                let events = copilot.state.selection_log().history(&HistoryQuery {
                    since_seq: 0,
                    limit: usize::MAX,
                    ..HistoryQuery::default()
                });
                if events.len() >= count {
                    return events;
                }
                tokio::time::sleep(std::time::Duration::from_millis(5)).await;
            }
            panic!("the selection log holds fewer than {count} events");
        }

        fn states(events: &[SelectionEvent]) -> Vec<SelectionState> {
            events.iter().map(|event| event.state).collect()
        }

        #[tokio::test]
        async fn auto_success_records_selected_started_then_completed() {
            let copilot = copilot().await;
            mount_auto(&copilot, NATIVE_UPSTREAM_ID).await;
            mount_native_reply(&copilot).await;

            let (status, _) = send(
                &copilot,
                &with_session("selection-success"),
                &anthropic_body(COPILOT_AUTO_MODEL, false),
                RouteKind::Anthropic,
            )
            .await;

            assert_eq!(status, 200);
            let events = selection_events(&copilot, 3).await;
            assert_eq!(
                states(&events),
                [
                    SelectionState::Selected,
                    SelectionState::Started,
                    SelectionState::Completed,
                ]
            );
            assert!(
                events
                    .iter()
                    .all(|event| event.model == format!("{PROFILE}/{NATIVE_ID}"))
            );
            assert_eq!(events[0].tier.as_deref(), Some("balance"));
            assert!(events[0].worker.is_some());
            assert_eq!(events[2].status, Some(200));
            assert_eq!(events[0].attempt, events[2].attempt);
        }

        #[tokio::test]
        async fn auto_fallback_records_the_rejection_then_the_served_attempt() {
            let copilot = copilot().await;
            mount_auto(&copilot, NATIVE_UPSTREAM_ID).await;
            Mock::given(method("POST"))
                .and(path(MESSAGES_ENDPOINT))
                .respond_with(ResponseTemplate::new(429).set_body_json(json!({
                    "type": "error",
                    "error": {"type": "rate_limit_error", "message": "slow down"},
                })))
                .mount(&copilot.upstream)
                .await;
            Mock::given(method("POST"))
                .and(path(UPSTREAM_CHAT_PATH))
                .respond_with(chat_completion())
                .mount(&copilot.upstream)
                .await;
            let mut headers = with_session("selection-fallback");
            headers.insert(
                HEADER_FALLBACKS,
                HeaderValue::from_str(&format!("{PROFILE}/{PLAIN_ID}")).unwrap(),
            );

            let (status, _) = send(
                &copilot,
                &headers,
                &anthropic_body(COPILOT_AUTO_MODEL, false),
                RouteKind::Anthropic,
            )
            .await;

            assert_eq!(status, 200);
            let events = selection_events(&copilot, 5).await;
            assert_eq!(
                states(&events),
                [
                    SelectionState::Selected,
                    SelectionState::Rejected,
                    SelectionState::Selected,
                    SelectionState::Started,
                    SelectionState::Completed,
                ]
            );
            let models: Vec<&str> = events.iter().map(|event| event.model.as_str()).collect();
            let native = format!("{PROFILE}/{NATIVE_ID}");
            let plain = format!("{PROFILE}/{PLAIN_ID}");
            assert_eq!(
                models,
                [
                    native.as_str(),
                    native.as_str(),
                    plain.as_str(),
                    plain.as_str(),
                    plain.as_str(),
                ]
            );
            assert_eq!(events[1].status, Some(429));
        }

        #[tokio::test]
        async fn auto_stream_the_client_drops_records_cancelled() {
            let copilot = copilot().await;
            mount_auto(&copilot, NATIVE_UPSTREAM_ID).await;
            Mock::given(method("POST"))
                .and(path(MESSAGES_ENDPOINT))
                .respond_with(ResponseTemplate::new(200).set_body_raw(
                    "event: message_start\ndata: {\"type\":\"message_start\"}\n\n".as_bytes(),
                    "text/event-stream",
                ))
                .mount(&copilot.upstream)
                .await;

            let response = attempt_loop(
                &copilot.state,
                Method::POST,
                MESSAGES_ENDPOINT,
                &with_session("selection-drop"),
                Bytes::from(anthropic_body(COPILOT_AUTO_MODEL, true).to_string()),
                RouteKind::Anthropic,
            )
            .await
            .unwrap();
            drop(response);

            let events = selection_events(&copilot, 3).await;
            assert_eq!(
                states(&events),
                [
                    SelectionState::Selected,
                    SelectionState::Started,
                    SelectionState::Cancelled,
                ]
            );
            assert!(events[2].latency_ms.is_some());
        }

        /// The bytes a tracing subscriber writes, shared between the subscriber and the test.
        #[derive(Clone, Default)]
        struct LogBuffer(Arc<std::sync::Mutex<Vec<u8>>>);

        impl std::io::Write for LogBuffer {
            fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
                self.0.lock().unwrap().extend_from_slice(bytes);
                Ok(bytes.len())
            }

            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }

        impl<'writer> tracing_subscriber::fmt::MakeWriter<'writer> for LogBuffer {
            type Writer = LogBuffer;

            fn make_writer(&'writer self) -> LogBuffer {
                self.clone()
            }
        }

        #[tokio::test]
        async fn a_cancelled_stream_logs_the_client_path_and_the_upstream_path() {
            // Without a global subscriber, a parallel test's first event caches the callsite as
            // disabled, and this test's scoped subscriber then misses it. One global sink prevents it.
            static GLOBAL_SINK: std::sync::Once = std::sync::Once::new();
            GLOBAL_SINK.call_once(|| {
                let _ = tracing::subscriber::set_global_default(
                    tracing_subscriber::fmt()
                        .with_writer(std::io::sink)
                        .finish(),
                );
            });
            let logs = LogBuffer::default();
            let subscriber = tracing_subscriber::fmt()
                .with_writer(logs.clone())
                .with_ansi(false)
                .finish();
            let _guard = tracing::subscriber::set_default(subscriber);
            let copilot = copilot().await;
            mount_auto(&copilot, NATIVE_UPSTREAM_ID).await;
            let frames = "event: message_start\ndata: {\"type\":\"message_start\"}\n\n";
            Mock::given(method("POST"))
                .and(path(UPSTREAM_CHAT_PATH))
                .respond_with(
                    ResponseTemplate::new(200).set_body_raw(frames.as_bytes(), "text/event-stream"),
                )
                .mount(&copilot.upstream)
                .await;
            let body = json!({
                "model": format!("{PROFILE}/{COPILOT_AUTO_MODEL}"),
                "messages": [{"role": "user", "content": "hi"}],
                "stream": true,
            });

            let response = attempt_loop(
                &copilot.state,
                Method::POST,
                "/v1/chat/completions",
                &with_session("cancel-log"),
                Bytes::from(body.to_string()),
                RouteKind::OpenAi,
            )
            .await
            .unwrap();
            let mut answer = response.into_body().into_data_stream();
            let first = futures_util::StreamExt::next(&mut answer)
                .await
                .unwrap()
                .unwrap();
            drop(answer);

            selection_events(&copilot, 3).await;
            let written = String::from_utf8(logs.0.lock().unwrap().clone()).unwrap();
            assert!(
                written.contains("client_path=\"/v1/chat/completions\""),
                "{written}"
            );
            assert!(
                written.contains("upstream_path=\"/chat/completions\""),
                "{written}"
            );
            assert!(
                written.contains(&format!("bytes_sent={}", first.len())),
                "{written}"
            );
            assert!(written.contains("upstream_end=\"open\""), "{written}");
        }

        #[tokio::test]
        async fn direct_model_records_no_selection() {
            let copilot = copilot().await;
            mount_native_reply(&copilot).await;

            let (status, _) = send(
                &copilot,
                &client_headers(),
                &anthropic_body(NATIVE_ID, false),
                RouteKind::Anthropic,
            )
            .await;

            assert_eq!(status, 200);
            assert!(
                copilot
                    .state
                    .selection_log()
                    .history(&crate::schemas::history_query::HistoryQuery {
                        limit: usize::MAX,
                        ..Default::default()
                    })
                    .is_empty()
            );
        }

        #[tokio::test]
        async fn over_long_session_id_is_recorded_hashed() {
            let copilot = copilot().await;
            mount_auto(&copilot, NATIVE_UPSTREAM_ID).await;
            mount_native_reply(&copilot).await;
            let too_long = "a".repeat(session_source::SESSION_ID_MAX_LEN + 1);
            let hashed = session_source::normalize(too_long.as_bytes()).unwrap();

            send_for_headers(
                &copilot,
                &with_session(&too_long),
                &anthropic_body(COPILOT_AUTO_MODEL, false),
                RouteKind::Anthropic,
            )
            .await;

            let decisions = copilot.state.copilot_auto().decisions().recent(None, 10);
            assert_eq!(decisions.len(), 1);
            assert_eq!(decisions[0].decision.session.as_deref(), Some(&*hashed));
            assert!(
                copilot
                    .state
                    .copilot_auto()
                    .decisions()
                    .recent(Some(&too_long), 1)
                    .is_empty()
            );
        }

        #[tokio::test]
        async fn auto_on_v1_messages_bridges_a_responses_only_pick_without_a_swap() {
            let copilot = copilot().await;
            mount_auto(&copilot, RESPONSES_ONLY_ID).await;
            mount_responses_reply(&copilot, &responses_text_reply("bridged")).await;

            let headers = send_for_headers(
                &copilot,
                &client_headers(),
                &anthropic_body(COPILOT_AUTO_MODEL, false),
                RouteKind::Anthropic,
            )
            .await;

            let served = format!("{PROFILE}/{RESPONSES_ONLY_ID}");
            assert_eq!(header(&headers, HEADER_SERVED_MODEL), Some(served.as_str()));
            assert_eq!(header(&headers, HEADER_AUTO_REASON), Some("test pick"));
            let sent = requests_to(&copilot, RESPONSES_ENDPOINT).await;
            assert_eq!(sent_json(&sent[0])["model"], RESPONSES_ONLY_ID);
            assert_eq!(session_tokens(&sent[0]), [AUTO_SESSION]);
            assert!(requests_to(&copilot, MESSAGES_ENDPOINT).await.is_empty());
        }

        fn list_responses_only_model(copilot: &Copilot) {
            copilot.state.set_copilot_catalog(
                PROFILE,
                vec![json!({"id": RESPONSES_ONLY_ID, "supported_endpoints": ["/responses"]})],
            );
        }

        async fn mount_responses_reply(copilot: &Copilot, reply: &Value) {
            Mock::given(method("POST"))
                .and(path(RESPONSES_ENDPOINT))
                .respond_with(ResponseTemplate::new(200).set_body_json(reply))
                .mount(&copilot.upstream)
                .await;
        }

        fn responses_text_reply(text: &str) -> Value {
            json!({
                "id": "resp_1",
                "status": "completed",
                "output": [{"type": "message", "id": "m_1", "role": "assistant",
                            "content": [{"type": "output_text", "text": text}]}],
                "usage": {"input_tokens": 9, "output_tokens": 2},
            })
        }

        fn responses_tool_reply() -> Value {
            json!({
                "id": "resp_tool",
                "status": "completed",
                "output": [{"type": "function_call", "id": "fc_1", "call_id": "call_1",
                            "name": "weather", "arguments": "{\"city\":\"Oslo\"}"}],
                "usage": {"input_tokens": 12, "output_tokens": 5},
            })
        }

        async fn send_anthropic(copilot: &Copilot, body: &Value) -> Value {
            let (status, bytes) =
                send(copilot, &client_headers(), body, RouteKind::Anthropic).await;
            assert_eq!(status, 200);
            serde_json::from_slice(&bytes).unwrap()
        }

        #[tokio::test]
        async fn responses_only_model_on_v1_messages_is_bridged_to_responses() {
            let copilot = copilot().await;
            list_responses_only_model(&copilot);
            mount_responses_reply(&copilot, &responses_text_reply("bridged")).await;
            let mut body = anthropic_body(RESPONSES_ONLY_ID, false);
            body["system"] = json!("be terse");

            let reply = send_anthropic(&copilot, &body).await;

            assert_eq!(
                reply,
                json!({
                    "id": "msg_resp_1",
                    "type": "message",
                    "role": "assistant",
                    "model": format!("{PROFILE}/{RESPONSES_ONLY_ID}"),
                    "content": [{"type": "text", "text": "bridged"}],
                    "stop_reason": "end_turn",
                    "stop_sequence": null,
                    "usage": {"input_tokens": 9, "output_tokens": 2},
                })
            );
            let sent = requests_to(&copilot, RESPONSES_ENDPOINT).await;
            assert_eq!(
                sent_json(&sent[0]),
                json!({
                    "model": RESPONSES_ONLY_ID,
                    "instructions": "be terse",
                    "input": [{"type": "message", "role": "user",
                               "content": [{"type": "input_text", "text": "hi"}]}],
                    "max_output_tokens": 64,
                    "stream": false,
                    "reasoning": {"effort": "low"},
                    "store": false,
                })
            );
            assert_eq!(
                header(&sent[0].headers, "accept-encoding"),
                Some("identity")
            );
            assert!(requests_to(&copilot, UPSTREAM_CHAT_PATH).await.is_empty());
        }

        #[tokio::test]
        async fn claude_on_chat_completions_gets_copilot_breakpoints_and_the_same_prompt() {
            let copilot = copilot().await;
            Mock::given(method("POST"))
                .and(path(UPSTREAM_CHAT_PATH))
                .respond_with(chat_completion())
                .mount(&copilot.upstream)
                .await;
            let body = json!({
                "model": format!("{PROFILE}/{NATIVE_ID}"),
                "messages": [
                    {"role": "system", "content": "be terse"},
                    {"role": "user", "content": "one"},
                    {"role": "assistant", "content": "two"},
                    {"role": "user", "content": "three"},
                ],
            });

            send(&copilot, &client_headers(), &body, RouteKind::OpenAi).await;

            let requests = requests_to(&copilot, UPSTREAM_CHAT_PATH).await;
            let mut expected = body;
            expected["model"] = json!(NATIVE_UPSTREAM_ID);
            for index in [0, 2, 3] {
                expected["messages"][index]["copilot_cache_control"] = json!({"type": "ephemeral"});
            }
            assert_eq!(
                requests[0].body.as_slice(),
                serde_json::to_vec(&expected).unwrap()
            );
        }

        #[tokio::test]
        async fn responses_bridge_sends_the_session_as_prompt_cache_key() {
            let copilot = copilot().await;
            list_responses_only_model(&copilot);
            mount_responses_reply(&copilot, &responses_text_reply("bridged")).await;
            let body = json!({
                "model": format!("{PROFILE}/{RESPONSES_ONLY_ID}"),
                "messages": [{"role": "user", "content": "hi"}],
            });

            send(
                &copilot,
                &with_session("ses-cache-1"),
                &body,
                RouteKind::OpenAi,
            )
            .await;
            send(&copilot, &client_headers(), &body, RouteKind::OpenAi).await;

            let sent = requests_to(&copilot, RESPONSES_ENDPOINT).await;
            assert_eq!(sent_json(&sent[0])["prompt_cache_key"], "ses-cache-1");
            assert!(sent_json(&sent[1]).get("prompt_cache_key").is_none());
        }

        #[tokio::test]
        async fn a_client_prompt_cache_key_is_kept_on_a_passthrough_responses_request() {
            let copilot = copilot().await;
            mount_responses_reply(&copilot, &responses_text_reply("ok")).await;
            let body = json!({
                "model": format!("{PROFILE}/{RESPONSES_ONLY_ID}"),
                "input": "hi",
                "prompt_cache_key": "client-key",
            });
            let mut headers = with_session("ses-cache-2");
            headers.insert("content-type", HeaderValue::from_static("application/json"));

            let response = attempt_loop(
                &copilot.state,
                Method::POST,
                "/v1/responses",
                &headers,
                Bytes::from(body.to_string()),
                RouteKind::OpenAi,
            )
            .await
            .unwrap();

            assert_eq!(response.status(), 200);
            let sent = requests_to(&copilot, RESPONSES_ENDPOINT).await;
            assert_eq!(sent_json(&sent[0])["prompt_cache_key"], "client-key");
        }

        #[tokio::test]
        async fn responses_only_model_on_chat_completions_is_bridged_to_responses() {
            let copilot = copilot().await;
            list_responses_only_model(&copilot);
            mount_responses_reply(&copilot, &responses_text_reply("bridged")).await;
            let body = json!({
                "model": format!("{PROFILE}/{RESPONSES_ONLY_ID}"),
                "temperature": 0.5,
                "messages": [
                    {"role": "system", "content": "be terse"},
                    {"role": "user", "content": "hi"},
                ],
            });

            let (status, bytes) = send(&copilot, &client_headers(), &body, RouteKind::OpenAi).await;

            assert_eq!(status, 200);
            assert_eq!(
                serde_json::from_slice::<Value>(&bytes).unwrap(),
                json!({
                    "id": "resp_1",
                    "object": "chat.completion",
                    "created": 0,
                    "model": format!("{PROFILE}/{RESPONSES_ONLY_ID}"),
                    "choices": [{"index": 0, "finish_reason": "stop",
                                 "message": {"role": "assistant", "content": "bridged"}}],
                    "usage": {"prompt_tokens": 9, "completion_tokens": 2, "total_tokens": 11},
                })
            );
            let sent = requests_to(&copilot, RESPONSES_ENDPOINT).await;
            assert_eq!(
                sent_json(&sent[0]),
                json!({
                    "model": RESPONSES_ONLY_ID,
                    "input": [
                        {"type": "message", "role": "developer",
                         "content": [{"type": "input_text", "text": "be terse"}]},
                        {"type": "message", "role": "user",
                         "content": [{"type": "input_text", "text": "hi"}]},
                    ],
                    "store": false,
                })
            );
            assert!(requests_to(&copilot, UPSTREAM_CHAT_PATH).await.is_empty());
        }

        const MIXED_ID: &str = "mai-code-2-flash";
        const NO_ENDPOINT_BODY: &str =
            r#"{"error":{"message":"no model endpoints available given user constraints"}}"#;

        /// A model that lists chat-completions and `/responses`, as Copilot lists MAI models.
        fn list_mixed_model(copilot: &Copilot) {
            copilot.state.set_copilot_catalog(
                PROFILE,
                vec![json!({"id": MIXED_ID, "supported_endpoints": ["/chat/completions", "/responses"]})],
            );
        }

        #[tokio::test]
        async fn refused_chat_completions_is_retried_on_responses_then_skipped() {
            let copilot = copilot().await;
            list_mixed_model(&copilot);
            Mock::given(method("POST"))
                .and(path(UPSTREAM_CHAT_PATH))
                .respond_with(
                    ResponseTemplate::new(400).set_body_raw(NO_ENDPOINT_BODY, "application/json"),
                )
                .mount(&copilot.upstream)
                .await;
            mount_responses_reply(&copilot, &responses_text_reply("bridged")).await;
            let body = chat_body(MIXED_ID, false);

            let (status, bytes) = send(&copilot, &client_headers(), &body, RouteKind::OpenAi).await;

            assert_eq!(status, 200);
            let reply: Value = serde_json::from_slice(&bytes).unwrap();
            assert_eq!(reply["choices"][0]["message"]["content"], "bridged");
            assert_eq!(requests_to(&copilot, UPSTREAM_CHAT_PATH).await.len(), 1);
            assert_eq!(requests_to(&copilot, RESPONSES_ENDPOINT).await.len(), 1);
            assert!(
                copilot
                    .state
                    .endpoint_refused(PROFILE, MIXED_ID, CHAT_ENDPOINT)
            );

            let (status, _) = send(&copilot, &client_headers(), &body, RouteKind::OpenAi).await;

            assert_eq!(status, 200);
            assert_eq!(
                requests_to(&copilot, UPSTREAM_CHAT_PATH).await.len(),
                1,
                "a learned refusal is not sent to chat-completions again"
            );
            assert_eq!(requests_to(&copilot, RESPONSES_ENDPOINT).await.len(), 2);
        }

        #[tokio::test]
        async fn refused_only_endpoint_returns_the_400_without_a_resend() {
            let copilot = copilot().await;
            copilot.state.set_copilot_catalog(
                PROFILE,
                vec![json!({"id": MIXED_ID, "supported_endpoints": ["/chat/completions"]})],
            );
            Mock::given(method("POST"))
                .and(path(UPSTREAM_CHAT_PATH))
                .respond_with(
                    ResponseTemplate::new(400).set_body_raw(NO_ENDPOINT_BODY, "application/json"),
                )
                .mount(&copilot.upstream)
                .await;

            let (status, bytes) = send(
                &copilot,
                &client_headers(),
                &chat_body(MIXED_ID, false),
                RouteKind::OpenAi,
            )
            .await;

            assert_eq!(status, 400);
            assert!(String::from_utf8_lossy(&bytes).contains(NO_ENDPOINT_REFUSAL));
            assert_eq!(copilot.upstream.received_requests().await.unwrap().len(), 1);
            assert!(
                copilot
                    .state
                    .endpoint_refused(PROFILE, MIXED_ID, CHAT_ENDPOINT)
            );
        }

        #[tokio::test]
        async fn other_bad_request_passes_through_and_teaches_nothing() {
            let copilot = copilot().await;
            list_mixed_model(&copilot);
            Mock::given(method("POST"))
                .and(path(UPSTREAM_CHAT_PATH))
                .respond_with(
                    ResponseTemplate::new(400)
                        .set_body_json(json!({"error": {"message": "bad field"}})),
                )
                .mount(&copilot.upstream)
                .await;

            let (status, _) = send(
                &copilot,
                &client_headers(),
                &chat_body(MIXED_ID, false),
                RouteKind::OpenAi,
            )
            .await;

            assert_eq!(status, 400);
            assert!(
                !copilot
                    .state
                    .endpoint_refused(PROFILE, MIXED_ID, CHAT_ENDPOINT)
            );
            assert!(requests_to(&copilot, RESPONSES_ENDPOINT).await.is_empty());
        }

        #[tokio::test]
        async fn bridged_chat_stream_becomes_chat_chunks_ending_in_done() {
            let copilot = copilot().await;
            list_responses_only_model(&copilot);
            let upstream: String = [
                json!({"type": "response.created", "response": {"id": "resp_s", "created_at": 7}}),
                json!({"type": "response.output_text.delta", "output_index": 0, "delta": "hi"}),
                json!({"type": "response.completed", "response": {"id": "resp_s", "status": "completed",
                       "usage": {"input_tokens": 4, "output_tokens": 2}}}),
            ]
            .map(|event| format!("event: {}\ndata: {event}\n\n", event["type"].as_str().unwrap()))
            .concat();
            Mock::given(method("POST"))
                .and(path(RESPONSES_ENDPOINT))
                .respond_with(
                    ResponseTemplate::new(200).set_body_raw(upstream, "text/event-stream"),
                )
                .mount(&copilot.upstream)
                .await;
            let mut body = chat_body(RESPONSES_ONLY_ID, true);
            body["stream_options"] = json!({"include_usage": true});

            let (status, bytes) = send(&copilot, &client_headers(), &body, RouteKind::OpenAi).await;

            assert_eq!(status, 200);
            let text = String::from_utf8(bytes.to_vec()).unwrap();
            assert!(text.ends_with("data: [DONE]\n\n"), "{text}");
            let chunks: Vec<Value> = text
                .split("\n\n")
                .filter_map(|frame| frame.strip_prefix("data: "))
                .filter(|payload| *payload != "[DONE]")
                .map(|payload| serde_json::from_str(payload).unwrap())
                .collect();
            let served = format!("{PROFILE}/{RESPONSES_ONLY_ID}");
            assert_eq!(chunks.len(), 3, "{text}");
            assert_eq!(
                chunks[0]["choices"][0]["delta"],
                json!({"role": "assistant", "content": "hi"})
            );
            assert_eq!(chunks[1]["choices"][0]["finish_reason"], "stop");
            assert_eq!(chunks[2]["choices"], json!([]));
            assert_eq!(chunks[2]["usage"]["prompt_tokens"], 4);
            assert_eq!(chunks[2]["model"], served.as_str());
            let sent = requests_to(&copilot, RESPONSES_ENDPOINT).await;
            assert_eq!(sent_json(&sent[0])["stream"], true);
            assert!(requests_to(&copilot, UPSTREAM_CHAT_PATH).await.is_empty());
        }

        #[tokio::test]
        async fn chat_feature_a_responses_only_model_cannot_carry_is_a_400_not_a_drop() {
            let copilot = copilot().await;
            list_responses_only_model(&copilot);
            let mut body = chat_body(RESPONSES_ONLY_ID, false);
            body["response_format"] = json!({"type": "json_object"});

            let refused = attempt_loop(
                &copilot.state,
                Method::POST,
                "/v1/chat/completions",
                &client_headers(),
                Bytes::from(body.to_string()),
                RouteKind::OpenAi,
            )
            .await;

            assert!(
                matches!(&refused, Err(AppError::BadRequest(message)) if message.contains("response_format")),
                "the unsupported field must be refused before any upstream call"
            );
            assert!(requests_to(&copilot, RESPONSES_ENDPOINT).await.is_empty());
            assert!(requests_to(&copilot, UPSTREAM_CHAT_PATH).await.is_empty());
        }

        #[tokio::test]
        async fn bridged_stream_pins_item_ids_and_streams_anthropic_events() {
            let copilot = copilot().await;
            list_responses_only_model(&copilot);
            let upstream = [
                json!({"type": "response.created", "response": {"id": "resp_s"}}),
                json!({"type": "response.output_item.added", "output_index": 0, "item": {"id": "msg_a", "type": "message"}}),
                json!({"type": "response.output_text.delta", "output_index": 0, "item_id": "msg_b", "delta": "hi"}),
                json!({"type": "response.output_text.delta", "output_index": 0, "item_id": "msg_c", "delta": "!"}),
                json!({"type": "response.output_item.done", "output_index": 0, "item": {"id": "msg_d", "type": "message"}}),
                json!({"type": "response.completed", "response": {"status": "completed",
                       "usage": {"input_tokens": 4, "output_tokens": 2}}}),
            ]
            .map(|event| format!("event: {}\ndata: {event}\n\n", event["type"].as_str().unwrap()))
            .concat();
            Mock::given(method("POST"))
                .and(path(RESPONSES_ENDPOINT))
                .respond_with(
                    ResponseTemplate::new(200).set_body_raw(upstream, "text/event-stream"),
                )
                .mount(&copilot.upstream)
                .await;

            let (status, bytes) = send(
                &copilot,
                &client_headers(),
                &anthropic_body(RESPONSES_ONLY_ID, true),
                RouteKind::Anthropic,
            )
            .await;

            assert_eq!(status, 200);
            let text = String::from_utf8(bytes.to_vec()).unwrap();
            let events: Vec<(&str, Value)> = text
                .split("\n\n")
                .filter(|frame| frame.starts_with("event: "))
                .map(|frame| {
                    let (name, data) = frame.split_once('\n').unwrap();
                    let data = data.strip_prefix("data: ").unwrap();
                    (
                        name.trim_start_matches("event: "),
                        serde_json::from_str(data).unwrap(),
                    )
                })
                .collect();
            let names: Vec<&str> = events.iter().map(|(name, _)| *name).collect();
            assert_eq!(
                names,
                [
                    "message_start",
                    "content_block_start",
                    "content_block_delta",
                    "content_block_delta",
                    "content_block_stop",
                    "message_delta",
                    "message_stop",
                ],
                "{text}"
            );
            assert_eq!(
                events[2].1["delta"],
                json!({"type": "text_delta", "text": "hi"})
            );
            assert_eq!(
                events[5].1["usage"],
                json!({"input_tokens": 4, "output_tokens": 2})
            );
            let sent = requests_to(&copilot, RESPONSES_ENDPOINT).await;
            assert_eq!(sent_json(&sent[0])["stream"], true);
        }

        #[tokio::test]
        async fn bridged_tool_call_round_trips_through_tool_result() {
            let copilot = copilot().await;
            list_responses_only_model(&copilot);
            Mock::given(method("POST"))
                .and(path(RESPONSES_ENDPOINT))
                .and(|request: &Request| {
                    sent_json(request)["input"].as_array().is_some_and(|items| {
                        items
                            .iter()
                            .any(|item| item["type"] == "function_call_output")
                    })
                })
                .respond_with(
                    ResponseTemplate::new(200).set_body_json(responses_text_reply("sunny in Oslo")),
                )
                .with_priority(1)
                .mount(&copilot.upstream)
                .await;
            mount_responses_reply(&copilot, &responses_tool_reply()).await;
            let tools = json!([{"name": "weather", "input_schema": {"type": "object",
                "properties": {"city": {"type": "string"}}}}]);
            let mut first_turn = anthropic_body(RESPONSES_ONLY_ID, false);
            first_turn["tools"] = tools.clone();

            let tool_call = send_anthropic(&copilot, &first_turn).await;

            assert_eq!(tool_call["stop_reason"], "tool_use");
            let tool_use = tool_call["content"][0].clone();
            assert_eq!(
                tool_use,
                json!({"type": "tool_use", "id": "call_1", "name": "weather", "input": {"city": "Oslo"}})
            );

            let mut second_turn = first_turn.clone();
            second_turn["messages"] = json!([
                {"role": "user", "content": "hi"},
                {"role": "assistant", "content": [tool_use]},
                {"role": "user", "content": [
                    {"type": "tool_result", "tool_use_id": "call_1", "content": "sunny"},
                ]},
            ]);
            let answer = send_anthropic(&copilot, &second_turn).await;

            assert_eq!(
                answer["content"],
                json!([{"type": "text", "text": "sunny in Oslo"}])
            );
            assert_eq!(answer["stop_reason"], "end_turn");
            let sent = requests_to(&copilot, RESPONSES_ENDPOINT).await;
            assert_eq!(sent.len(), 2);
            assert_eq!(
                sent_json(&sent[1])["input"],
                json!([
                    {"type": "message", "role": "user", "content": [{"type": "input_text", "text": "hi"}]},
                    {"type": "function_call", "call_id": "call_1", "name": "weather",
                     "arguments": "{\"city\":\"Oslo\"}"},
                    {"type": "function_call_output", "call_id": "call_1", "output": "sunny"},
                ])
            );
            assert_eq!(sent_json(&sent[1])["tools"][0]["name"], "weather");
        }

        #[tokio::test]
        async fn bridged_error_reply_is_forwarded_unmodified() {
            let copilot = copilot().await;
            list_responses_only_model(&copilot);
            let error = json!({"error": {"message": "bad input", "code": "invalid"}});
            Mock::given(method("POST"))
                .and(path(RESPONSES_ENDPOINT))
                .respond_with(ResponseTemplate::new(400).set_body_json(&error))
                .mount(&copilot.upstream)
                .await;

            let (status, bytes) = send(
                &copilot,
                &client_headers(),
                &anthropic_body(RESPONSES_ONLY_ID, false),
                RouteKind::Anthropic,
            )
            .await;

            assert_eq!(status, 400);
            assert_eq!(serde_json::from_slice::<Value>(&bytes).unwrap(), error);
        }

        #[test]
        fn session_id_outside_the_allowed_charset_is_hashed() {
            let session = |value: &str| claude_code_session_id(&with_session(value));

            assert_eq!(session("abc.DEF_1-2").as_deref(), Some("abc.DEF_1-2"));
            assert_eq!(session(""), None);
            for odd in ["has space", "semi;colon"] {
                let hashed = session(odd).unwrap();
                assert!(hashed.starts_with("h-"), "{odd}");
                assert!(session_source::valid(hashed.as_bytes()), "{odd}");
            }
            assert_eq!(claude_code_session_id(&client_headers()), None);
        }

        #[test]
        fn opencode_header_names_the_session_when_present() {
            let mut headers = client_headers();
            headers.insert(
                crate::consts::HEADER_SESSION_ID,
                HeaderValue::from_static("ses_oc_unit"),
            );

            assert_eq!(
                claude_code_session_id(&headers).as_deref(),
                Some("ses_oc_unit")
            );
        }

        #[test]
        fn opencode_session_header_is_preserved_for_usage_rows() {
            let mut headers = client_headers();
            headers.insert(
                crate::consts::HEADER_SESSION_ID,
                HeaderValue::from_static("ses_usage_1"),
            );

            let outcome = RequestOutcome {
                session_id: claude_code_session_id(&headers),
                ..RequestOutcome::default()
            };

            assert_eq!(outcome.session_id.as_deref(), Some("ses_usage_1"));
        }

        #[test]
        fn internal_request_preserves_the_opencode_session_header() {
            let mut headers = client_headers();
            headers.insert(
                crate::consts::HEADER_SESSION_ID,
                HeaderValue::from_static("ses_internal_1"),
            );

            let session_id = claude_code_session_id(&headers);
            let outcome = RequestOutcome {
                session_id,
                ..RequestOutcome::default()
            };

            assert_eq!(outcome.session_id.as_deref(), Some("ses_internal_1"));
        }

        #[test]
        fn hub_session_header_wins_over_the_claude_code_header() {
            let mut headers = client_headers();
            headers.insert(
                crate::consts::HEADER_SESSION_ID,
                HeaderValue::from_static("ses_oc1"),
            );

            assert_eq!(claude_code_session_id(&headers).as_deref(), Some("ses_oc1"));

            headers.insert(
                session_source::HEADER_CLAUDE_CODE_SESSION_ID,
                HeaderValue::from_static("cc-1"),
            );
            assert_eq!(claude_code_session_id(&headers).as_deref(), Some("ses_oc1"));
        }

        #[tokio::test]
        async fn non_ascii_selection_reason_is_sanitised_and_truncated_in_the_header() {
            let copilot = copilot().await;
            let reason = format!("medium complexity \u{2014} {}", "x".repeat(400));
            mount_auto_with_reason(&copilot, NATIVE_UPSTREAM_ID, &reason).await;
            mount_native_reply(&copilot).await;

            let headers = send_for_headers(
                &copilot,
                &client_headers(),
                &anthropic_body(COPILOT_AUTO_MODEL, false),
                RouteKind::Anthropic,
            )
            .await;

            let sent = header(&headers, HEADER_AUTO_REASON).unwrap();
            assert_eq!(sent.len(), AUTO_REASON_HEADER_MAX_CHARS);
            assert!(sent.starts_with("medium complexity ? xxx"), "{sent}");
            let auto_pick = format!("{PROFILE}/{NATIVE_ID}");
            assert_eq!(header(&headers, HEADER_AUTO_PICK), Some(auto_pick.as_str()));
            assert_eq!(
                header(&headers, HEADER_SERVED_MODEL),
                Some(auto_pick.as_str())
            );
        }

        /// An Anthropic body whose latest turn carries one image part.
        fn anthropic_image_body(model: &str) -> Value {
            json!({
                "model": format!("{PROFILE}/{model}"),
                "max_tokens": 64,
                "messages": [{"role": "user", "content": [
                    {"type": "image", "source": {"type": "base64", "media_type": "image/png", "data": "AAAA"}},
                    {"type": "text", "text": "what is this"},
                ]}],
            })
        }

        /// An Anthropic body of about `prompt_tokens` estimated tokens, at one token per four bytes.
        fn long_anthropic_body(model: &str, prompt_tokens: usize) -> Value {
            json!({
                "model": format!("{PROFILE}/{model}"),
                "max_tokens": 64,
                "messages": [{"role": "user", "content": "x".repeat(prompt_tokens * 4)}],
            })
        }

        /// A descriptor for `qualified_id` that reports `vision`.
        fn described(qualified_id: &str, vision: Option<bool>) -> ModelDescriptor {
            ModelDescriptor {
                vision,
                ..ModelDescriptor::for_test(qualified_id)
            }
        }

        /// The model each chat completion sent upstream named, in arrival order.
        async fn chat_models(copilot: &Copilot) -> Vec<String> {
            requests_to(copilot, UPSTREAM_CHAT_PATH)
                .await
                .iter()
                .map(|request| sent_json(request)["model"].as_str().unwrap().to_string())
                .collect()
        }

        /// The 400 message of a request that no model can serve. Panics when the request is served.
        async fn refused_message(
            copilot: &Copilot,
            request_path: &str,
            route: RouteKind,
            headers: &HeaderMap,
            body: &Value,
        ) -> String {
            let Err(error) = attempt_loop(
                &copilot.state,
                Method::POST,
                request_path,
                headers,
                Bytes::from(body.to_string()),
                route,
            )
            .await
            else {
                panic!("the request was served, not refused");
            };
            let AppError::BadRequest(message) = error else {
                panic!("expected a 400, got {error:?}");
            };
            message
        }

        fn fallback_to(model: &str) -> HeaderMap {
            let mut headers = client_headers();
            headers.insert(
                HEADER_FALLBACKS,
                HeaderValue::from_str(&format!("{PROFILE}/{model}")).unwrap(),
            );
            headers
        }

        #[tokio::test]
        async fn image_request_skips_a_text_only_model_and_reaches_a_vision_fallback() {
            let copilot = copilot().await;
            copilot.state.set_model_descriptors(vec![
                described(&format!("{PROFILE}/{PLAIN_ID}"), Some(false)),
                described(&format!("{PROFILE}/{TRANSLATED_ID}"), Some(true)),
            ]);
            Mock::given(method("POST"))
                .and(path(UPSTREAM_CHAT_PATH))
                .respond_with(chat_completion())
                .mount(&copilot.upstream)
                .await;

            let (status, _) = send(
                &copilot,
                &fallback_to(TRANSLATED_ID),
                &anthropic_image_body(PLAIN_ID),
                RouteKind::Anthropic,
            )
            .await;

            assert_eq!(status, 200);
            assert_eq!(chat_models(&copilot).await, [TRANSLATED_UPSTREAM_ID]);
        }

        #[tokio::test]
        async fn image_request_to_a_text_only_model_is_refused_without_an_upstream_call() {
            let copilot = copilot().await;
            copilot.state.set_model_descriptors(vec![described(
                &format!("{PROFILE}/{PLAIN_ID}"),
                Some(false),
            )]);

            let message = refused_message(
                &copilot,
                MESSAGES_ENDPOINT,
                RouteKind::Anthropic,
                &client_headers(),
                &anthropic_image_body(PLAIN_ID),
            )
            .await;

            assert_eq!(message, "copilot/gpt-4.1: image input is not supported");
            assert!(
                copilot
                    .upstream
                    .received_requests()
                    .await
                    .unwrap()
                    .is_empty()
            );
        }

        #[tokio::test]
        async fn a_500_that_refuses_images_teaches_the_model_and_later_image_requests_skip_it() {
            let copilot = copilot().await;
            copilot.state.set_model_descriptors(vec![
                described(&format!("{PROFILE}/{PLAIN_ID}"), None),
                described(&format!("{PROFILE}/{TRANSLATED_ID}"), Some(true)),
            ]);
            Mock::given(method("POST"))
                .and(path(UPSTREAM_CHAT_PATH))
                .and(body_partial_json(json!({"model": PLAIN_ID})))
                .respond_with(
                    ResponseTemplate::new(500).set_body_string("image input is not supported"),
                )
                .mount(&copilot.upstream)
                .await;
            Mock::given(method("POST"))
                .and(path(UPSTREAM_CHAT_PATH))
                .and(body_partial_json(json!({"model": TRANSLATED_UPSTREAM_ID})))
                .respond_with(chat_completion())
                .mount(&copilot.upstream)
                .await;
            let headers = fallback_to(TRANSLATED_ID);

            let (first, _) = send(
                &copilot,
                &headers,
                &anthropic_image_body(PLAIN_ID),
                RouteKind::Anthropic,
            )
            .await;
            let (second, _) = send(
                &copilot,
                &headers,
                &anthropic_image_body(PLAIN_ID),
                RouteKind::Anthropic,
            )
            .await;

            assert_eq!((first, second), (200, 200));
            assert!(copilot.state.vision_unsupported(PROFILE, PLAIN_ID));
            assert_eq!(
                chat_models(&copilot).await,
                [PLAIN_ID, TRANSLATED_UPSTREAM_ID, TRANSLATED_UPSTREAM_ID]
            );
        }

        #[tokio::test]
        async fn fallback_whose_known_limit_is_below_the_prompt_is_skipped() {
            let copilot = copilot().await;
            copilot
                .state
                .model_limits()
                .learn(PROFILE, PLAIN_ID, 1_000, 1);
            Mock::given(method("POST"))
                .and(path(UPSTREAM_CHAT_PATH))
                .respond_with(chat_completion())
                .mount(&copilot.upstream)
                .await;

            let (status, _) = send(
                &copilot,
                &fallback_to(TRANSLATED_ID),
                &long_anthropic_body(PLAIN_ID, 2_000),
                RouteKind::Anthropic,
            )
            .await;

            assert_eq!(status, 200);
            assert_eq!(chat_models(&copilot).await, [TRANSLATED_UPSTREAM_ID]);
        }

        #[tokio::test]
        async fn responses_fallback_whose_primary_known_limit_is_below_the_prompt_is_used() {
            const BIG_ID: &str = "gpt-5-mini";
            let copilot = copilot().await;
            copilot.state.set_upstream_models(
                PROFILE,
                HashMap::from([
                    (PLAIN_ID.to_string(), entry(PLAIN_ID, false)),
                    (BIG_ID.to_string(), entry(BIG_ID, false)),
                ]),
            );
            copilot
                .state
                .model_limits()
                .learn(PROFILE, PLAIN_ID, 1_000, 1);
            Mock::given(method("POST"))
                .and(path(RESPONSES_ENDPOINT))
                .and(body_partial_json(json!({"model": PLAIN_ID})))
                .respond_with(prompt_too_long())
                .mount(&copilot.upstream)
                .await;
            Mock::given(method("POST"))
                .and(path(RESPONSES_ENDPOINT))
                .and(body_partial_json(json!({"model": BIG_ID})))
                .respond_with(ResponseTemplate::new(200).set_body_json(responses_text_reply("ok")))
                .mount(&copilot.upstream)
                .await;
            let body =
                json!({"model": format!("{PROFILE}/{PLAIN_ID}"), "input": "x".repeat(8_000)});

            let response = attempt_loop(
                &copilot.state,
                Method::POST,
                "/v1/responses",
                &fallback_to(BIG_ID),
                Bytes::from(body.to_string()),
                RouteKind::OpenAi,
            )
            .await
            .unwrap();

            assert_eq!(response.status(), StatusCode::OK);
            assert_eq!(requests_to(&copilot, RESPONSES_ENDPOINT).await.len(), 1);
        }

        #[tokio::test]
        async fn responses_prompt_estimated_over_every_known_limit_reaches_the_upstream() {
            let copilot = copilot().await;
            copilot
                .state
                .model_limits()
                .learn(PROFILE, PLAIN_ID, 1_000, 1);
            Mock::given(method("POST"))
                .and(path(RESPONSES_ENDPOINT))
                .respond_with(ResponseTemplate::new(200).set_body_json(responses_text_reply("ok")))
                .expect(2)
                .mount(&copilot.upstream)
                .await;

            for input in [
                json!([{"role": "user", "content": "x".repeat(8_000)}]),
                json!([
                    {"type": "reasoning", "summary": [], "encrypted_content": "a".repeat(8_000)},
                    {"role": "user", "content": "hi"},
                ]),
            ] {
                let body = json!({"model": format!("{PROFILE}/{PLAIN_ID}"), "input": input});
                let response = attempt_loop(
                    &copilot.state,
                    Method::POST,
                    "/v1/responses?test=1",
                    &client_headers(),
                    Bytes::from(body.to_string()),
                    RouteKind::OpenAi,
                )
                .await
                .expect("the upstream decides when no other model remains");
                assert_eq!(response.status(), StatusCode::OK);
            }
        }

        #[tokio::test]
        async fn responses_context_rejection_is_renamed_and_still_teaches_the_limit() {
            for streams in [true, false] {
                let copilot = copilot().await;
                Mock::given(method("POST"))
                    .and(path(RESPONSES_ENDPOINT))
                    .respond_with(prompt_too_long())
                    .mount(&copilot.upstream)
                    .await;
                let body = json!({
                    "model": format!("{PROFILE}/{PLAIN_ID}"),
                    "input": "hi",
                    "stream": streams,
                });

                let response = attempt_loop(
                    &copilot.state,
                    Method::POST,
                    "/v1/responses",
                    &client_headers(),
                    Bytes::from(body.to_string()),
                    RouteKind::OpenAi,
                )
                .await
                .unwrap();

                assert_eq!(response.status(), StatusCode::BAD_REQUEST);
                let raw = axum::body::to_bytes(response.into_body(), usize::MAX)
                    .await
                    .unwrap();
                let error = serde_json::from_slice::<Value>(&raw).unwrap()["error"].clone();
                assert_eq!(error["code"], "context_length_exceeded");
                assert_eq!(
                    error["message"],
                    "prompt is too long: 1200000 tokens > 900000 maximum"
                );
                for _ in 0..100 {
                    if learned_limit(&copilot, PLAIN_ID).is_some()
                        && copilot.state.stats().snapshot("all", false).overview.errors == 1
                    {
                        break;
                    }
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
                assert_eq!(learned_limit(&copilot, PLAIN_ID), Some(900_000));
                assert_eq!(
                    copilot.state.stats().snapshot("all", false).overview.errors,
                    1
                );
            }
        }

        #[tokio::test]
        async fn chat_plain_413_becomes_a_context_overflow_the_client_compacts_on() {
            for streams in [true, false] {
                let copilot = copilot().await;
                Mock::given(method("POST"))
                    .and(path(UPSTREAM_CHAT_PATH))
                    .respond_with(
                        ResponseTemplate::new(413)
                            .insert_header("content-type", "text/plain")
                            .set_body_string("Request Entity Too Large"),
                    )
                    .mount(&copilot.upstream)
                    .await;
                let body = json!({
                    "model": format!("{PROFILE}/{PLAIN_ID}"),
                    "messages": [{"role": "user", "content": "hi"}],
                    "stream": streams,
                });

                let response = attempt_loop(
                    &copilot.state,
                    Method::POST,
                    "/v1/chat/completions",
                    &client_headers(),
                    Bytes::from(body.to_string()),
                    RouteKind::OpenAi,
                )
                .await
                .unwrap();

                assert_eq!(response.status(), StatusCode::PAYLOAD_TOO_LARGE);
                assert_eq!(
                    response.headers()["content-type"],
                    "application/json",
                    "streams={streams}"
                );
                let raw = axum::body::to_bytes(response.into_body(), usize::MAX)
                    .await
                    .unwrap();
                let error = serde_json::from_slice::<Value>(&raw).unwrap()["error"].clone();
                assert_eq!(error["code"], "context_length_exceeded");
                assert!(
                    error["message"]
                        .as_str()
                        .unwrap()
                        .starts_with("prompt is too long")
                );
            }
        }

        fn with_rules(copilot: &Copilot, yaml: &str) {
            let env = |_: &str| None;
            let mut rules = crate::ext::rules::parse(yaml, false, &env).unwrap();
            let hooks = rules.take_hooks();
            let mut all = crate::ext::builtin::builtins();
            all.push(std::sync::Arc::new(rules));
            copilot
                .state
                .set_extensions(crate::ext::ExtensionSet::new(all).with_hooks(hooks));
        }

        #[derive(Clone)]
        struct Team(&'static str);

        /// Stores a `Team` when a request starts and reports it when the outcome is recorded.
        struct Stash(std::sync::Arc<std::sync::Mutex<Vec<(String, u16)>>>);

        impl crate::ext::Extension for Stash {
            fn name(&self) -> &'static str {
                "stash"
            }

            fn on_request(&self, ctx: &mut crate::ext::RequestCtx<'_>) -> crate::ext::Flow {
                ctx.state_mut().insert(Team("blue"));
                crate::ext::Flow::Continue
            }

            fn on_complete(&self, ctx: &crate::ext::CompleteCtx<'_>) {
                let team = ctx.state().get::<Team>().map_or("none", |team| team.0);
                self.0.lock().unwrap().push((team.to_owned(), ctx.status()));
            }
        }

        /// One Responses request to `PLAIN_ID`: its warning header and the body sent upstream.
        async fn cache_warning_request(copilot: &Copilot) -> (Option<String>, String) {
            let body = json!({"model": format!("{PROFILE}/{PLAIN_ID}"), "input": "hi"}).to_string();
            let response = attempt_loop(
                &copilot.state,
                Method::POST,
                "/v1/responses",
                &client_headers(),
                Bytes::from(body),
                RouteKind::OpenAi,
            )
            .await
            .unwrap();
            let header = response
                .headers()
                .get(cache_warning::HEADER)
                .map(|value| value.to_str().unwrap().to_owned());
            let sent = copilot.upstream.received_requests().await.unwrap();
            let sent = String::from_utf8(sent.last().unwrap().body.clone()).unwrap();
            (header, sent)
        }

        #[tokio::test]
        async fn cache_warning_marks_only_a_broken_model_and_edits_the_prompt_only_when_on() {
            let copilot = copilot().await;
            Mock::given(method("POST"))
                .and(path(RESPONSES_ENDPOINT))
                .respond_with(ResponseTemplate::new(200).set_body_json(responses_text_reply("ok")))
                .mount(&copilot.upstream)
                .await;
            let model = format!("{PROFILE}/{PLAIN_ID}");

            let (header, healthy) = cache_warning_request(&copilot).await;
            assert_eq!(header, None);

            let now = crate::services::store::now_ms();
            copilot.state.cache_health().mark_broken(&model, now);
            let (header, off) = cache_warning_request(&copilot).await;
            assert_eq!(header, Some(cache_warning::header_value(&model)));
            assert_eq!(off, healthy);
            // The request took the one warning of this mark, so no later request logs again.
            assert!(
                copilot
                    .state
                    .cache_health()
                    .take_warning(&model, now)
                    .is_none()
            );
            let listed = copilot.state.notifier().list();
            assert_eq!(listed.iter().filter(|n| n.source == "cache").count(), 1);

            let mut config = (*copilot.state.config()).clone();
            config.cache_warning_prompt = true;
            copilot.state.swap_config(config).unwrap();
            let (_, on) = cache_warning_request(&copilot).await;
            assert_eq!(on.matches(cache_warning::PROMPT_LINE).count(), 1);
        }

        #[tokio::test]
        async fn request_state_reaches_the_complete_phase() {
            let copilot = copilot().await;
            let seen = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
            let mut all = crate::ext::builtin::builtins();
            all.push(std::sync::Arc::new(Stash(std::sync::Arc::clone(&seen))));
            copilot
                .state
                .set_extensions(crate::ext::ExtensionSet::new(all));
            Mock::given(method("POST"))
                .and(path(RESPONSES_ENDPOINT))
                .respond_with(ResponseTemplate::new(200).set_body_json(responses_text_reply("ok")))
                .mount(&copilot.upstream)
                .await;
            let body = json!({"model": format!("{PROFILE}/{PLAIN_ID}"), "input": "hi"});

            let response = attempt_loop(
                &copilot.state,
                Method::POST,
                "/v1/responses",
                &client_headers(),
                Bytes::from(body.to_string()),
                RouteKind::OpenAi,
            )
            .await
            .unwrap();
            axum::body::to_bytes(response.into_body(), usize::MAX)
                .await
                .unwrap();
            for _ in 0..100 {
                if !seen.lock().unwrap().is_empty() {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }

            assert_eq!(*seen.lock().unwrap(), [("blue".to_owned(), 200)]);
        }

        #[tokio::test]
        async fn an_attempt_hook_patches_the_body_the_upstream_receives() {
            let copilot = copilot().await;
            let hook = MockServer::start().await;
            Mock::given(method("POST"))
                .and(path("/tune"))
                .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                    "action": "patch",
                    "set_headers": {"x-reviewed": "1"},
                    "body_patch": [{"op": "add", "path": "/metadata/reviewed", "value": true}],
                })))
                .mount(&hook)
                .await;
            with_rules(
                &copilot,
                &format!(
                    "hooks: [{{name: tune, phase: attempt, url: '{}/tune', match: {{profile: copilot}}}}]",
                    hook.uri()
                ),
            );
            Mock::given(method("POST"))
                .and(path(RESPONSES_ENDPOINT))
                .respond_with(ResponseTemplate::new(200).set_body_json(responses_text_reply("ok")))
                .mount(&copilot.upstream)
                .await;
            let body = json!({"model": format!("{PROFILE}/{PLAIN_ID}"), "input": "hi"});

            let response = attempt_loop(
                &copilot.state,
                Method::POST,
                "/v1/responses",
                &client_headers(),
                Bytes::from(body.to_string()),
                RouteKind::OpenAi,
            )
            .await
            .unwrap();

            assert_eq!(response.status(), StatusCode::OK);
            let sent = requests_to(&copilot, RESPONSES_ENDPOINT).await;
            assert_eq!(sent_json(&sent[0])["metadata"]["reviewed"], true);
            assert_eq!(sent[0].headers["x-reviewed"], "1");
            assert_eq!(hook.received_requests().await.unwrap().len(), 1);
        }

        #[tokio::test]
        async fn a_request_hook_that_fails_closed_stops_the_request_before_the_upstream() {
            let copilot = copilot().await;
            with_rules(
                &copilot,
                "hooks: [{name: guard, phase: request, url: 'http://127.0.0.1:9/check', fail: closed, timeout_ms: 200}]",
            );
            let body = json!({"model": format!("{PROFILE}/{PLAIN_ID}"), "input": "hi"});

            let error = attempt_loop(
                &copilot.state,
                Method::POST,
                "/v1/responses",
                &client_headers(),
                Bytes::from(body.to_string()),
                RouteKind::OpenAi,
            )
            .await
            .unwrap_err();

            assert_eq!(error.status(), StatusCode::SERVICE_UNAVAILABLE);
            assert!(
                error.message().contains("`guard` failed"),
                "{}",
                error.message()
            );
            assert!(requests_to(&copilot, RESPONSES_ENDPOINT).await.is_empty());
        }

        #[tokio::test]
        async fn an_attempt_reject_ends_the_smart_auto_selection() {
            let copilot = copilot().await;
            with_rules(
                &copilot,
                "rules: [{name: closed, phase: attempt, actions: [{reject: {status: 503, message: closed}}]}]",
            );
            let body = json!({
                "model": format!("{PROFILE}/{COPILOT_AUTO_MODEL}"),
                "messages": [{"role": "user", "content": "hi"}],
            });

            let error = attempt_loop(
                &copilot.state,
                Method::POST,
                "/v1/chat/completions",
                &with_session("attempt-reject"),
                Bytes::from(body.to_string()),
                RouteKind::OpenAi,
            )
            .await
            .unwrap_err();

            assert_eq!(error.status(), StatusCode::SERVICE_UNAVAILABLE);
            let events = selection_events(&copilot, 2).await;
            let states: Vec<_> = events.iter().map(|event| event.state).collect();
            assert_eq!(states, [SelectionState::Selected, SelectionState::Rejected]);
            assert!(requests_to(&copilot, UPSTREAM_CHAT_PATH).await.is_empty());
        }

        #[tokio::test]
        async fn an_unbuffered_request_still_passes_the_request_phase() {
            let copilot = copilot().await;
            with_rules(
                &copilot,
                "rules: [{name: ci, phase: request, match: {header: {x-client: ci}}, actions: [{reject: {status: 403, message: no ci}}, {set_header: {x-unused: '1'}}]}, {name: tag, phase: request, match: {header_absent: x-client}, actions: [{set_header: {x-tag: '1'}}]}]",
            );
            let mut ci = client_headers();
            ci.insert("x-client", HeaderValue::from_static("ci"));

            let error =
                headers_only_request_phase(&copilot.state, &Method::POST, "/v1/responses", &ci)
                    .await
                    .unwrap_err();
            let tagged = headers_only_request_phase(
                &copilot.state,
                &Method::GET,
                "/v1/models/copilot/gpt-5",
                &client_headers(),
            )
            .await
            .unwrap();

            assert_eq!(error.status(), StatusCode::FORBIDDEN);
            assert_eq!(tagged.unwrap()["x-tag"], "1");
        }

        #[tokio::test]
        async fn a_request_rule_rejects_before_any_upstream_call() {
            let copilot = copilot().await;
            with_rules(
                &copilot,
                "rules: [{name: ci, phase: request, match: {header: {x-client: ci}}, actions: [{reject: {status: 403, message: no ci}}]}]",
            );
            let mut headers = client_headers();
            headers.insert("x-client", HeaderValue::from_static("ci"));
            let body = json!({"model": format!("{PROFILE}/{PLAIN_ID}"), "input": "hi"});

            let error = attempt_loop(
                &copilot.state,
                Method::POST,
                "/v1/responses",
                &headers,
                Bytes::from(body.to_string()),
                RouteKind::OpenAi,
            )
            .await
            .unwrap_err();

            assert_eq!(error.status(), StatusCode::FORBIDDEN);
            assert_eq!(error.message(), "no ci");
            assert!(requests_to(&copilot, RESPONSES_ENDPOINT).await.is_empty());
        }

        #[tokio::test]
        async fn an_attempt_rule_changes_the_body_sent_upstream() {
            let copilot = copilot().await;
            with_rules(
                &copilot,
                "rules: [{name: no-temp, phase: attempt, match: {profile: copilot}, actions: [{remove_field: /temperature}, {set_header: {x-team: blue}}]}]",
            );
            Mock::given(method("POST"))
                .and(path(RESPONSES_ENDPOINT))
                .respond_with(ResponseTemplate::new(200).set_body_json(responses_text_reply("ok")))
                .mount(&copilot.upstream)
                .await;
            let body =
                json!({"model": format!("{PROFILE}/{PLAIN_ID}"), "input": "hi", "temperature": 1});

            let response = attempt_loop(
                &copilot.state,
                Method::POST,
                "/v1/responses",
                &client_headers(),
                Bytes::from(body.to_string()),
                RouteKind::OpenAi,
            )
            .await
            .unwrap();

            assert_eq!(response.status(), StatusCode::OK);
            let sent = requests_to(&copilot, RESPONSES_ENDPOINT).await;
            assert!(sent_json(&sent[0]).get("temperature").is_none());
            assert_eq!(sent[0].headers["x-team"], "blue");
        }

        #[tokio::test]
        async fn a_response_rule_retries_on_the_next_fallback() {
            const BIG_ID: &str = "gpt-5-mini";
            let copilot = copilot().await;
            copilot.state.set_upstream_models(
                PROFILE,
                HashMap::from([
                    (PLAIN_ID.to_string(), entry(PLAIN_ID, false)),
                    (BIG_ID.to_string(), entry(BIG_ID, false)),
                ]),
            );
            with_rules(
                &copilot,
                "rules: [{name: busy, phase: response, match: {status: 400, error_code: busy}, actions: [{retry_next: true}]}]",
            );
            Mock::given(method("POST"))
                .and(path(RESPONSES_ENDPOINT))
                .and(body_partial_json(json!({"model": PLAIN_ID})))
                .respond_with(
                    ResponseTemplate::new(400)
                        .set_body_json(json!({"error": {"code": "busy", "message": "try later"}})),
                )
                .mount(&copilot.upstream)
                .await;
            Mock::given(method("POST"))
                .and(path(RESPONSES_ENDPOINT))
                .and(body_partial_json(json!({"model": BIG_ID})))
                .respond_with(ResponseTemplate::new(200).set_body_json(responses_text_reply("ok")))
                .mount(&copilot.upstream)
                .await;
            let body = json!({"model": format!("{PROFILE}/{PLAIN_ID}"), "input": "hi"});

            let response = attempt_loop(
                &copilot.state,
                Method::POST,
                "/v1/responses",
                &fallback_to(BIG_ID),
                Bytes::from(body.to_string()),
                RouteKind::OpenAi,
            )
            .await
            .unwrap();

            assert_eq!(response.status(), StatusCode::OK);
            assert_eq!(requests_to(&copilot, RESPONSES_ENDPOINT).await.len(), 2);
        }

        #[tokio::test]
        async fn a_response_rule_changes_only_what_the_client_gets() {
            let copilot = copilot().await;
            with_rules(
                &copilot,
                "rules: [{name: shape, phase: response, match: {status: 400}, actions: [{set_field: {/error/message: shortened}}, {set_header: {x-rule: shape}}]}]",
            );
            Mock::given(method("POST"))
                .and(path(RESPONSES_ENDPOINT))
                .respond_with(prompt_too_long())
                .mount(&copilot.upstream)
                .await;
            let body = json!({"model": format!("{PROFILE}/{PLAIN_ID}"), "input": "hi"});

            let response = attempt_loop(
                &copilot.state,
                Method::POST,
                "/v1/responses",
                &client_headers(),
                Bytes::from(body.to_string()),
                RouteKind::OpenAi,
            )
            .await
            .unwrap();

            assert_eq!(response.status(), StatusCode::BAD_REQUEST);
            assert_eq!(response.headers()["x-rule"], "shape");
            let raw = axum::body::to_bytes(response.into_body(), usize::MAX)
                .await
                .unwrap();
            let error = serde_json::from_slice::<Value>(&raw).unwrap()["error"].clone();
            assert_eq!(error["message"], "shortened");
            assert_eq!(error["code"], "context_length_exceeded");
            for _ in 0..100 {
                if learned_limit(&copilot, PLAIN_ID).is_some() {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            assert_eq!(learned_limit(&copilot, PLAIN_ID), Some(900_000));
        }

        #[tokio::test]
        async fn responses_prompt_over_every_known_limit_goes_to_the_largest_limit() {
            const BIG_ID: &str = "gpt-5-mini";
            let copilot = copilot().await;
            copilot.state.set_upstream_models(
                PROFILE,
                HashMap::from([
                    (PLAIN_ID.to_string(), entry(PLAIN_ID, false)),
                    (BIG_ID.to_string(), entry(BIG_ID, false)),
                ]),
            );
            copilot
                .state
                .model_limits()
                .learn(PROFILE, PLAIN_ID, 1_000, 1);
            copilot
                .state
                .model_limits()
                .learn(PROFILE, BIG_ID, 2_000, 1);
            Mock::given(method("POST"))
                .and(path(RESPONSES_ENDPOINT))
                .respond_with(ResponseTemplate::new(200).set_body_json(responses_text_reply("ok")))
                .mount(&copilot.upstream)
                .await;
            let body =
                json!({"model": format!("{PROFILE}/{PLAIN_ID}"), "input": "x".repeat(16_000)});

            let response = attempt_loop(
                &copilot.state,
                Method::POST,
                "/v1/responses",
                &fallback_to(BIG_ID),
                Bytes::from(body.to_string()),
                RouteKind::OpenAi,
            )
            .await
            .unwrap();

            assert_eq!(response.status(), StatusCode::OK);
            let sent = requests_to(&copilot, RESPONSES_ENDPOINT).await;
            assert_eq!(sent.len(), 1);
            assert_eq!(sent_json(&sent[0])["model"], BIG_ID);
        }

        #[tokio::test]
        async fn responses_body_padded_with_json_whitespace_reaches_the_upstream() {
            const KNOWN_LIMIT: u64 = 922_000;
            const PADDED_BYTES: usize = 5_546_304;
            let copilot = copilot().await;
            copilot
                .state
                .model_limits()
                .learn(PROFILE, PLAIN_ID, KNOWN_LIMIT, 1);
            Mock::given(method("POST"))
                .and(path(RESPONSES_ENDPOINT))
                .respond_with(ResponseTemplate::new(200).set_body_json(responses_text_reply("ok")))
                .mount(&copilot.upstream)
                .await;
            let mut body = json!({"model": format!("{PROFILE}/{PLAIN_ID}"), "input": "hi"})
                .to_string()
                .into_bytes();
            body.resize(PADDED_BYTES, b' ');
            let estimate = estimated_text_tokens(body.len());
            assert!(estimate * 100 > KNOWN_LIMIT * PROMPT_REFUSAL_MARGIN_PERCENT);

            let response = attempt_loop(
                &copilot.state,
                Method::POST,
                "/v1/responses",
                &client_headers(),
                Bytes::from(body),
                RouteKind::OpenAi,
            )
            .await
            .expect("whitespace is not prompt tokens");

            assert_eq!(response.status(), StatusCode::OK);
            assert_eq!(requests_to(&copilot, RESPONSES_ENDPOINT).await.len(), 1);
        }

        #[tokio::test]
        async fn responses_unrelated_upstream_error_passes_through_unchanged() {
            let copilot = copilot().await;
            let error =
                json!({"error": {"code": "invalid_request_error", "message": "bad tool schema"}});
            Mock::given(method("POST"))
                .and(path(RESPONSES_ENDPOINT))
                .respond_with(ResponseTemplate::new(400).set_body_json(&error))
                .mount(&copilot.upstream)
                .await;
            let body =
                json!({"model": format!("{PROFILE}/{PLAIN_ID}"), "input": "hi", "stream": true});

            let response = attempt_loop(
                &copilot.state,
                Method::POST,
                "/v1/responses",
                &client_headers(),
                Bytes::from(body.to_string()),
                RouteKind::OpenAi,
            )
            .await
            .unwrap();

            assert_eq!(response.status(), StatusCode::BAD_REQUEST);
            let raw = axum::body::to_bytes(response.into_body(), usize::MAX)
                .await
                .unwrap();
            assert_eq!(serde_json::from_slice::<Value>(&raw).unwrap(), error);
        }

        #[tokio::test]
        async fn responses_image_to_a_text_only_model_is_still_refused_without_an_upstream_call() {
            let copilot = copilot().await;
            copilot.state.set_model_descriptors(vec![described(
                &format!("{PROFILE}/{PLAIN_ID}"),
                Some(false),
            )]);
            let body = json!({
                "model": format!("{PROFILE}/{PLAIN_ID}"),
                "input": [{"role": "user", "content": [
                    {"type": "input_image", "image_url": "data:image/png;base64,AAAA"},
                ]}],
            });

            let message = refused_message(
                &copilot,
                "/v1/responses",
                RouteKind::OpenAi,
                &client_headers(),
                &body,
            )
            .await;

            assert_eq!(message, "copilot/gpt-4.1: image input is not supported");
            assert!(requests_to(&copilot, RESPONSES_ENDPOINT).await.is_empty());
        }

        #[tokio::test]
        async fn twenty_large_images_plus_one_hundred_k_text_fit_the_200k_window() {
            let copilot = copilot().await;
            copilot
                .state
                .model_limits()
                .learn(PROFILE, PLAIN_ID, 200_000, 1);
            Mock::given(method("POST"))
                .and(path(UPSTREAM_CHAT_PATH))
                .respond_with(chat_completion())
                .mount(&copilot.upstream)
                .await;
            let image = "A".repeat(300 * 1024);
            let text = "word ".repeat(100_000);
            let body = json!({
                "model": format!("{PROFILE}/{PLAIN_ID}"),
                "messages": [{
                    "role": "user",
                    "content": std::iter::once(json!({"type": "text", "text": text}))
                        .chain((0..20).map(|_| json!({
                            "type": "image_url",
                            "image_url": {"url": format!("data:image/png;base64,{image}")}
                        })))
                        .collect::<Vec<_>>()
                }]
            });

            let response = attempt_loop(
                &copilot.state,
                Method::POST,
                "/v1/chat/completions",
                &client_headers(),
                Bytes::from(body.to_string()),
                RouteKind::OpenAi,
            )
            .await
            .unwrap();

            assert_eq!(response.status(), StatusCode::OK);
            assert_eq!(chat_models(&copilot).await, [PLAIN_ID]);
        }

        #[tokio::test]
        async fn chat_completions_prompt_over_the_only_known_limit_is_still_refused() {
            let copilot = copilot().await;
            copilot
                .state
                .model_limits()
                .learn(PROFILE, PLAIN_ID, 1_000, 1);
            let body = json!({
                "model": format!("{PROFILE}/{PLAIN_ID}"),
                "messages": [{"role": "user", "content": "x".repeat(8_000)}],
            });

            let message = refused_message(
                &copilot,
                "/v1/chat/completions",
                RouteKind::OpenAi,
                &client_headers(),
                &body,
            )
            .await;

            assert!(
                message.ends_with("is over the known limit of 1000 tokens"),
                "{message}"
            );
            assert!(
                copilot
                    .upstream
                    .received_requests()
                    .await
                    .unwrap()
                    .is_empty()
            );
        }

        #[tokio::test]
        async fn model_with_no_known_limit_is_still_tried_with_a_large_prompt() {
            let copilot = copilot().await;
            Mock::given(method("POST"))
                .and(path(UPSTREAM_CHAT_PATH))
                .respond_with(chat_completion())
                .mount(&copilot.upstream)
                .await;

            let (status, _) = send(
                &copilot,
                &client_headers(),
                &long_anthropic_body(PLAIN_ID, 2_000),
                RouteKind::Anthropic,
            )
            .await;

            assert_eq!(status, 200);
            assert_eq!(chat_models(&copilot).await, [PLAIN_ID]);
        }

        #[tokio::test]
        async fn prompt_over_the_only_known_limit_is_refused_without_an_upstream_call() {
            let copilot = copilot().await;
            copilot
                .state
                .model_limits()
                .learn(PROFILE, PLAIN_ID, 1_000, 1);

            let message = refused_message(
                &copilot,
                MESSAGES_ENDPOINT,
                RouteKind::Anthropic,
                &client_headers(),
                &long_anthropic_body(PLAIN_ID, 2_000),
            )
            .await;

            assert!(
                message.starts_with("prompt is too long: ")
                    && message.contains(" maximum. copilot/gpt-4.1: a prompt of about "),
                "{message}"
            );
            assert!(
                message.ends_with("is over the known limit of 1000 tokens"),
                "{message}"
            );
            assert!(
                copilot
                    .upstream
                    .received_requests()
                    .await
                    .unwrap()
                    .is_empty()
            );
        }

        #[tokio::test]
        async fn a_rejection_message_teaches_the_limit_for_later_requests() {
            let rejections = [
                json!({"error": {"message": "prompt token count of 2500 exceeds the limit of 1000"}}),
                json!({"error": {"message": "prompt is too long: 2500 tokens > 1000 maximum"}}),
            ];
            for rejection in rejections {
                let copilot = copilot().await;
                Mock::given(method("POST"))
                    .and(path(MESSAGES_ENDPOINT))
                    .respond_with(ResponseTemplate::new(400).set_body_json(rejection))
                    .mount(&copilot.upstream)
                    .await;

                let (first, _) = send(
                    &copilot,
                    &client_headers(),
                    &long_anthropic_body(NATIVE_ID, 500),
                    RouteKind::Anthropic,
                )
                .await;

                assert_eq!(first, 400);
                // The streamed path learns in its stats task, after the body ends.
                for _ in 0..100 {
                    if copilot
                        .state
                        .rejected_prompt_limit(PROFILE, NATIVE_UPSTREAM_ID)
                        .is_some()
                    {
                        break;
                    }
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
                assert_eq!(
                    copilot
                        .state
                        .rejected_prompt_limit(PROFILE, NATIVE_UPSTREAM_ID),
                    Some(1_000)
                );

                let message = refused_message(
                    &copilot,
                    MESSAGES_ENDPOINT,
                    RouteKind::Anthropic,
                    &client_headers(),
                    &long_anthropic_body(NATIVE_ID, 2_000),
                )
                .await;

                assert!(
                    message.starts_with("prompt is too long: ")
                        && message
                            .contains(" maximum. copilot/claude-opus-4-5: a prompt of about "),
                    "{message}"
                );
                assert!(
                    message.ends_with("is over the known limit of 1000 tokens"),
                    "{message}"
                );
                assert_eq!(requests_to(&copilot, MESSAGES_ENDPOINT).await.len(), 1);
            }
        }

        #[tokio::test]
        async fn prompt_estimated_within_the_margin_is_sent_upstream() {
            let copilot = copilot().await;
            copilot
                .state
                .model_limits()
                .learn(PROFILE, PLAIN_ID, 1_000, 1);

            Mock::given(method("POST"))
                .and(path(UPSTREAM_CHAT_PATH))
                .respond_with(chat_completion())
                .mount(&copilot.upstream)
                .await;

            // 1,400 estimated tokens against a 1,000 limit: over the limit, inside the 150% margin.
            let (status, _) = send(
                &copilot,
                &client_headers(),
                &long_anthropic_body(PLAIN_ID, 1_400),
                RouteKind::Anthropic,
            )
            .await;

            assert_eq!(status, 200);
            assert_eq!(chat_models(&copilot).await, [PLAIN_ID]);
        }

        #[tokio::test]
        async fn the_lowest_known_limit_gates_the_request() {
            let copilot = copilot().await;
            copilot
                .state
                .model_limits()
                .learn(PROFILE, NATIVE_UPSTREAM_ID, 500, 1);
            copilot.state.learn_rejected_prompt_limit(
                PROFILE,
                NATIVE_UPSTREAM_ID,
                br#"{"error":{"message":"prompt is too long: 1200 tokens > 1000 maximum"}}"#,
            );

            let message = refused_message(
                &copilot,
                MESSAGES_ENDPOINT,
                RouteKind::Anthropic,
                &client_headers(),
                &long_anthropic_body(NATIVE_ID, 800),
            )
            .await;

            assert!(
                message.ends_with("is over the known limit of 500 tokens"),
                "{message}"
            );
        }

        #[tokio::test]
        async fn a_window_suffix_caps_the_known_limit_it_declares() {
            let copilot = copilot().await;
            copilot
                .state
                .model_limits()
                .learn(PROFILE, PLAIN_ID, 1_000_000, 1);

            let message = refused_message(
                &copilot,
                MESSAGES_ENDPOINT,
                RouteKind::Anthropic,
                &client_headers(),
                &long_anthropic_body(&format!("{PLAIN_ID}[200k]"), 400_000),
            )
            .await;

            assert!(
                message.ends_with("is over the known limit of 200000 tokens"),
                "{message}"
            );
        }

        fn listed_at(limit: u64) -> ModelDescriptor {
            ModelDescriptor {
                input: Some(crate::schemas::limit_evidence::LimitEvidence::new(
                    limit,
                    crate::schemas::evidence_source::EvidenceSource::Listed,
                    "test",
                    0.5,
                )),
                ..ModelDescriptor::for_test(&format!("{PROFILE}/{PLAIN_ID}"))
            }
        }

        #[tokio::test]
        async fn a_listing_only_limit_does_not_refuse_and_the_reply_teaches_the_real_one() {
            let copilot = copilot().await;
            copilot.state.set_model_descriptors(vec![listed_at(1_000)]);
            Mock::given(method("POST"))
                .and(path(UPSTREAM_CHAT_PATH))
                .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                    "id": "chatcmpl-1",
                    "choices": [{"index": 0, "message": {"role": "assistant", "content": "ok"},
                                 "finish_reason": "stop"}],
                    "usage": {"prompt_tokens": 5_000, "completion_tokens": 1},
                })))
                .mount(&copilot.upstream)
                .await;

            let (status, _) = send(
                &copilot,
                &client_headers(),
                &long_anthropic_body(PLAIN_ID, 5_000),
                RouteKind::Anthropic,
            )
            .await;

            assert_eq!(status, 200);
            assert_eq!(chat_models(&copilot).await.len(), 1);
            let learned = copilot.state.model_limits().for_profile(PROFILE);
            assert_eq!(learned[PLAIN_ID].limit, 5_000);
            assert_eq!(
                learned[PLAIN_ID].source,
                crate::services::model_limits::LimitSource::Observed
            );
        }

        #[tokio::test]
        async fn a_listing_only_limit_is_learned_from_the_rejection_when_upstream_refuses() {
            let copilot = copilot().await;
            copilot.state.set_model_descriptors(vec![listed_at(1_000)]);
            Mock::given(method("POST"))
                .and(path(RESPONSES_ENDPOINT))
                .respond_with(prompt_too_long())
                .mount(&copilot.upstream)
                .await;
            let body =
                json!({"model": format!("{PROFILE}/{PLAIN_ID}"), "input": "x".repeat(20_000)});

            let response = attempt_loop(
                &copilot.state,
                Method::POST,
                "/v1/responses",
                &client_headers(),
                Bytes::from(body.to_string()),
                RouteKind::OpenAi,
            )
            .await
            .expect("the over-listing prompt reaches the upstream");

            assert_eq!(response.status(), StatusCode::BAD_REQUEST);
            assert_eq!(requests_to(&copilot, RESPONSES_ENDPOINT).await.len(), 1);
            for _ in 0..100 {
                if learned_limit(&copilot, PLAIN_ID).is_some() {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
            assert_eq!(learned_limit(&copilot, PLAIN_ID), Some(900_000));
        }

        #[tokio::test]
        async fn a_learned_limit_still_refuses_over_it() {
            let copilot = copilot().await;
            copilot
                .state
                .set_model_descriptors(vec![listed_at(1_000_000)]);
            copilot
                .state
                .model_limits()
                .learn(PROFILE, PLAIN_ID, 1_000, 1);

            let message = refused_message(
                &copilot,
                MESSAGES_ENDPOINT,
                RouteKind::Anthropic,
                &client_headers(),
                &long_anthropic_body(PLAIN_ID, 5_000),
            )
            .await;

            assert!(
                message.ends_with("is over the known limit of 1000 tokens"),
                "{message}"
            );
        }

        #[tokio::test]
        async fn a_bare_id_of_a_1m_model_is_refused_above_200k() {
            let copilot = copilot().await;
            copilot
                .state
                .model_limits()
                .learn(PROFILE, PLAIN_ID, 1_000_000, 1);

            let message = refused_message(
                &copilot,
                MESSAGES_ENDPOINT,
                RouteKind::Anthropic,
                &client_headers(),
                &long_anthropic_body(PLAIN_ID, 400_000),
            )
            .await;

            assert!(
                message.ends_with("is over the known limit of 200000 tokens"),
                "{message}"
            );
            assert!(
                message.starts_with("prompt is too long: ")
                    && message.contains(" tokens > 200000 maximum. "),
                "{message}"
            );
        }

        #[tokio::test]
        async fn a_size_refusal_beside_another_refusal_keeps_the_plain_wording() {
            let copilot = copilot().await;
            copilot
                .state
                .model_limits()
                .learn(PROFILE, PLAIN_ID, 1_000, 1);
            let mut body = long_anthropic_body(PLAIN_ID, 4_000);
            body["model"] = json!(format!("{PROFILE}/{COPILOT_AUTO_MODEL}"));
            let mut headers = client_headers();
            headers.insert(
                crate::consts::HEADER_FALLBACKS,
                HeaderValue::from_str(&format!("{PROFILE}/{PLAIN_ID}")).unwrap(),
            );

            let message = refused_message(
                &copilot,
                NATIVE_COUNT_TOKENS_PATH,
                RouteKind::OpenAi,
                &headers,
                &body,
            )
            .await;

            assert!(
                message.starts_with("copilot/auto routes chat requests only"),
                "{message}"
            );
            assert!(
                message.ends_with("is over the known limit of 1000 tokens"),
                "{message}"
            );
        }

        #[tokio::test]
        async fn declared_window_holds_only_a_bare_1m_id_to_200k() {
            let copilot = copilot().await;
            copilot
                .state
                .model_limits()
                .learn(PROFILE, PLAIN_ID, 1_000_000, 1);
            let config = copilot.state.config();
            let bare = ModelId::parse(&format!("{PROFILE}/{PLAIN_ID}")).unwrap();
            let wide = ModelId::parse(&format!("{PROFILE}/{PLAIN_ID}[1m]")).unwrap();

            assert_eq!(
                declared_window(&copilot.state, &config, &HeaderMap::new(), bare).window,
                Some(200_000)
            );
            assert_eq!(
                declared_window(&copilot.state, &config, &HeaderMap::new(), wide).window,
                Some(1_000_000)
            );
        }

        #[tokio::test]
        async fn declared_window_leaves_a_bare_id_under_1m_alone() {
            let copilot = copilot().await;
            copilot
                .state
                .model_limits()
                .learn(PROFILE, PLAIN_ID, 200_000, 1);
            let config = copilot.state.config();
            let bare = ModelId::parse(&format!("{PROFILE}/{PLAIN_ID}")).unwrap();

            assert_eq!(
                declared_window(&copilot.state, &config, &HeaderMap::new(), bare).window,
                None
            );
        }

        #[tokio::test]
        async fn declared_window_reads_claude_codes_1m_beta_on_a_bare_id() {
            let copilot = copilot().await;
            copilot
                .state
                .model_limits()
                .learn(PROFILE, PLAIN_ID, 1_000_000, 1);
            let config = copilot.state.config();
            let bare = ModelId::parse(&format!("{PROFILE}/{PLAIN_ID}")).unwrap();
            let mut headers = HeaderMap::new();
            headers.insert(
                HEADER_ANTHROPIC_BETA,
                HeaderValue::from_static("claude-code-20250219, context-1m-2025-08-07"),
            );
            let mut other = HeaderMap::new();
            other.insert(
                HEADER_ANTHROPIC_BETA,
                HeaderValue::from_static("claude-code-20250219"),
            );

            assert_eq!(
                declared_window(&copilot.state, &config, &headers, bare.clone()).window,
                Some(1_000_000)
            );
            assert_eq!(
                declared_window(&copilot.state, &config, &other, bare).window,
                Some(200_000)
            );
        }

        #[tokio::test]
        async fn a_bare_id_sent_with_the_1m_beta_passes_the_200k_gate() {
            let copilot = copilot().await;
            copilot
                .state
                .model_limits()
                .learn(PROFILE, PLAIN_ID, 1_000_000, 1);
            Mock::given(method("POST"))
                .and(path(UPSTREAM_CHAT_PATH))
                .respond_with(chat_completion())
                .mount(&copilot.upstream)
                .await;
            let mut headers = client_headers();
            headers.insert(
                HEADER_ANTHROPIC_BETA,
                HeaderValue::from_static("context-1m-2025-08-07"),
            );

            let (status, _) = send(
                &copilot,
                &headers,
                &long_anthropic_body(PLAIN_ID, 400_000),
                RouteKind::Anthropic,
            )
            .await;

            assert_eq!(status, 200);
            assert_eq!(chat_models(&copilot).await, [PLAIN_ID]);
        }

        #[tokio::test]
        async fn a_bare_id_sent_with_the_1m_beta_is_refused_above_1m() {
            let copilot = copilot().await;
            copilot
                .state
                .model_limits()
                .learn(PROFILE, PLAIN_ID, 1_000_000, 1);
            let mut headers = client_headers();
            headers.insert(
                HEADER_ANTHROPIC_BETA,
                HeaderValue::from_static("context-1m-2025-08-07"),
            );

            let message = refused_message(
                &copilot,
                MESSAGES_ENDPOINT,
                RouteKind::Anthropic,
                &headers,
                &long_anthropic_body(PLAIN_ID, 1_600_000),
            )
            .await;

            assert!(
                message.starts_with("prompt is too long: ")
                    && message.contains(" tokens > 1000000 maximum. "),
                "{message}"
            );
            assert!(
                message.ends_with("is over the known limit of 1000000 tokens"),
                "{message}"
            );
            assert!(
                copilot
                    .upstream
                    .received_requests()
                    .await
                    .unwrap()
                    .is_empty()
            );
        }

        #[tokio::test]
        async fn copilot_auto_on_a_non_chat_path_is_refused_without_an_upstream_call() {
            let copilot = copilot().await;
            let body = json!({
                "model": format!("{PROFILE}/{COPILOT_AUTO_MODEL}"),
                "messages": [{"role": "user", "content": "hi"}],
            });

            let message = refused_message(
                &copilot,
                "/v1/messages/count_tokens",
                RouteKind::OpenAi,
                &client_headers(),
                &body,
            )
            .await;

            assert_eq!(
                message,
                "copilot/auto routes chat requests only; pick a model for /v1/messages/count_tokens"
            );
            assert!(
                copilot
                    .upstream
                    .received_requests()
                    .await
                    .unwrap()
                    .is_empty()
            );
        }

        /// Sets the profile's prefill guard budget, and gives `PLAIN_ID` a confident fit of
        /// 3.5 ms per token, so a 2,000-token prompt takes about 7.2 s to prefill.
        fn guard_plain_model(copilot: &Copilot, budget_ms: Option<u64>) {
            let mut config = (*copilot.state.config()).clone();
            for profile in &mut config.profiles {
                profile.tuner.prefill_guard = budget_ms;
            }
            copilot.state.swap_config(config).unwrap();
            copilot.state.local_tuner().set_fits(HashMap::from([(
                format!("{PROFILE}/{PLAIN_ID}"),
                crate::services::local_tuner::prefill::PrefillFit {
                    a: 3.5,
                    b: 0.0,
                    low_confidence: false,
                    max_tokens_seen: 100_000,
                },
            )]));
        }

        fn guard_events(copilot: &Copilot) -> Vec<Notification> {
            copilot
                .state
                .notifier()
                .list()
                .into_iter()
                .filter(|n| n.kind == NotificationKind::Guard)
                .collect()
        }

        #[tokio::test]
        async fn prefill_guard_skips_a_slow_model_and_reaches_the_fallback() {
            let copilot = copilot().await;
            guard_plain_model(&copilot, Some(1_000));
            Mock::given(method("POST"))
                .and(path(UPSTREAM_CHAT_PATH))
                .respond_with(chat_completion())
                .mount(&copilot.upstream)
                .await;

            let (status, _) = send(
                &copilot,
                &fallback_to(TRANSLATED_ID),
                &long_anthropic_body(PLAIN_ID, 2_000),
                RouteKind::Anthropic,
            )
            .await;

            assert_eq!(status, 200);
            assert_eq!(chat_models(&copilot).await, [TRANSLATED_UPSTREAM_ID]);
            let events = guard_events(&copilot);
            assert_eq!(events.len(), 1);
            let event = &events[0];
            assert_eq!(event.source, crate::services::local_tuner::rules::SOURCE);
            assert_eq!(event.rule.as_deref(), Some(PREFILL_GUARD_RULE));
            assert_eq!(event.severity, NotificationSeverity::Warning);
            assert_eq!(event.title, "Prefill guard skipped copilot/gpt-4.1");
            assert_eq!(event.profile.as_deref(), Some(PROFILE));
            assert_eq!(event.model.as_deref(), Some(PLAIN_ID));
            assert!(event.body.starts_with("copilot/gpt-4.1: prompt ~2k tokens"));
        }

        #[tokio::test]
        async fn prefill_guard_never_notifies_for_a_fallback_the_chain_does_not_reach() {
            let copilot = copilot().await;
            guard_plain_model(&copilot, Some(1_000));
            Mock::given(method("POST"))
                .and(path(UPSTREAM_CHAT_PATH))
                .respond_with(chat_completion())
                .mount(&copilot.upstream)
                .await;

            let (status, _) = send(
                &copilot,
                &fallback_to(PLAIN_ID),
                &long_anthropic_body(TRANSLATED_ID, 2_000),
                RouteKind::Anthropic,
            )
            .await;

            assert_eq!(status, 200);
            assert_eq!(chat_models(&copilot).await, [TRANSLATED_UPSTREAM_ID]);
            assert!(guard_events(&copilot).is_empty());
        }

        #[test]
        fn guard_events_count_only_positions_ahead_of_the_serving_model() {
            let guarded = vec![(0, "a"), (2, "c")];
            assert_eq!(skipped_ahead(guarded.clone(), Some(1)), ["a"]);
            assert_eq!(skipped_ahead(guarded.clone(), Some(0)), Vec::<&str>::new());
            assert_eq!(skipped_ahead(guarded, None), ["a", "c"]);
        }

        #[tokio::test]
        async fn prefill_guard_lets_count_tokens_through_to_the_local_estimate() {
            let copilot = copilot().await;
            guard_plain_model(&copilot, Some(1_000));
            let body = long_anthropic_body(PLAIN_ID, 2_000).to_string();

            let response = attempt_loop(
                &copilot.state,
                Method::POST,
                NATIVE_COUNT_TOKENS_PATH,
                &client_headers(),
                Bytes::from(body.clone()),
                RouteKind::OpenAi,
            )
            .await
            .unwrap();

            assert_eq!(response.status(), 200);
            let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
                .await
                .unwrap();
            let reply: Value = serde_json::from_slice(&bytes).unwrap();
            assert_eq!(reply["input_tokens"], estimated_text_tokens(body.len()));
            assert!(guard_events(&copilot).is_empty());
            assert!(
                copilot
                    .upstream
                    .received_requests()
                    .await
                    .unwrap()
                    .is_empty()
            );
        }

        #[tokio::test]
        async fn prefill_guard_on_the_only_model_answers_400_without_an_upstream_call() {
            let copilot = copilot().await;
            guard_plain_model(&copilot, Some(1_000));

            let message = refused_message(
                &copilot,
                MESSAGES_ENDPOINT,
                RouteKind::Anthropic,
                &client_headers(),
                &long_anthropic_body(PLAIN_ID, 2_000),
            )
            .await;

            assert!(
                message.starts_with("copilot/gpt-4.1: prompt ~2k tokens, expected ~"),
                "{message}"
            );
            assert!(
                message.ends_with("budget 1 s. Use a smaller prompt or another model"),
                "{message}"
            );
            assert!(
                copilot
                    .upstream
                    .received_requests()
                    .await
                    .unwrap()
                    .is_empty()
            );
            // A second refusal within the dedupe window adds no second guard event.
            refused_message(
                &copilot,
                MESSAGES_ENDPOINT,
                RouteKind::Anthropic,
                &client_headers(),
                &long_anthropic_body(PLAIN_ID, 2_000),
            )
            .await;
            assert_eq!(guard_events(&copilot).len(), 1);
        }

        #[tokio::test]
        async fn prefill_guard_passes_the_request_when_off_under_budget_or_unmeasured() {
            // Off, a budget the estimate fits in, and a model without a fit.
            let cases = [
                (None, PLAIN_ID),
                (Some(60_000), PLAIN_ID),
                (Some(1_000), TRANSLATED_ID),
            ];
            for (budget, model) in cases {
                let copilot = copilot().await;
                guard_plain_model(&copilot, budget);
                Mock::given(method("POST"))
                    .and(path(UPSTREAM_CHAT_PATH))
                    .respond_with(chat_completion())
                    .mount(&copilot.upstream)
                    .await;

                let (status, _) = send(
                    &copilot,
                    &client_headers(),
                    &long_anthropic_body(model, 2_000),
                    RouteKind::Anthropic,
                )
                .await;

                assert_eq!(status, 200, "{budget:?} {model}");
                assert_eq!(chat_models(&copilot).await.len(), 1, "{budget:?} {model}");
                assert!(guard_events(&copilot).is_empty(), "{budget:?} {model}");
            }
        }

        #[tokio::test]
        async fn prefill_guard_counts_only_the_new_tokens_after_a_warm_prefix() {
            let warm = copilot().await;
            let cold = copilot().await;
            for copilot in [&warm, &cold] {
                // 1.5 s at 3.5 ms per token admits about 430 cold tokens. The upstream's count of 5
                // differs from the hub's estimate, so the warm prefix must use the estimate.
                guard_plain_model(copilot, Some(1_500));
                Mock::given(method("POST"))
                    .and(path(UPSTREAM_CHAT_PATH))
                    .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                        "id": "chatcmpl-1",
                        "choices": [{
                            "index": 0,
                            "message": {"role": "assistant", "content": "ok"},
                            "finish_reason": "stop",
                        }],
                        "usage": {"prompt_tokens": 5, "completion_tokens": 1},
                    })))
                    .mount(&copilot.upstream)
                    .await;
            }

            let (first, _) = send(
                &warm,
                &client_headers(),
                &long_anthropic_body(PLAIN_ID, 300),
                RouteKind::Anthropic,
            )
            .await;
            let (follow_up, _) = send(
                &warm,
                &client_headers(),
                &long_anthropic_body(PLAIN_ID, 600),
                RouteKind::Anthropic,
            )
            .await;

            assert_eq!((first, follow_up), (200, 200));
            assert_eq!(chat_models(&warm).await.len(), 2);
            assert!(guard_events(&warm).is_empty());
            let message = refused_message(
                &cold,
                MESSAGES_ENDPOINT,
                RouteKind::Anthropic,
                &client_headers(),
                &long_anthropic_body(PLAIN_ID, 600),
            )
            .await;
            assert!(
                message.starts_with("copilot/gpt-4.1: prompt ~"),
                "{message}"
            );
            assert!(!message.contains("warm prefix"), "{message}");
        }
    }

    #[tokio::test]
    async fn a_ping_is_never_fed_through_the_transform() {
        let (sender, receiver) = tokio::sync::oneshot::channel::<StreamSummary>();
        let delta = "data: {\"choices\":[{\"delta\":{\"content\":\"hi\"}}]}\n\n";
        // The upstream stays silent until the test has seen two pings, so the
        // count never depends on how long the scheduler stalls the test. The
        // gate is flipped between `pump` calls on this single-task runtime.
        let released = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let gate = std::sync::Arc::clone(&released);
        let mut frames: std::vec::IntoIter<reqwest::Result<Bytes>> = vec![
            Ok(Bytes::from_static(delta.as_bytes())),
            Ok(Bytes::from_static(b"data: [DONE]\n\n")),
        ]
        .into_iter();
        let upstream: TestStream = stream::poll_fn(move |_cx| {
            if !gate.load(std::sync::atomic::Ordering::SeqCst) {
                return std::task::Poll::Pending;
            }
            std::task::Poll::Ready(frames.next())
        })
        .boxed();
        let mut state = state_for(upstream, Some(KEEPALIVE), Some(sender));
        state.transform = Some(BodyTransform::anthropic_stream(
            "p/m".to_string(),
            crate::services::tool_names::NameMap::default(),
        ));
        let mut chunks = Vec::new();
        while let Some((item, next)) = pump(state).await {
            let chunk = String::from_utf8(item.unwrap().to_vec()).unwrap();
            if chunk == SSE_KEEPALIVE_FRAME && ping_count(&chunks) + 1 == 2 {
                released.store(true, std::sync::atomic::Ordering::SeqCst);
            }
            chunks.push(chunk);
            state = next;
        }

        assert!(ping_count(&chunks) >= 2, "{chunks:?}");
        // The translator only ever saw the upstream frame, so it produced a
        // complete Anthropic message and no ping leaked into an event payload.
        let translated: String = chunks
            .iter()
            .filter(|c| *c != SSE_KEEPALIVE_FRAME)
            .cloned()
            .collect();
        assert!(translated.contains("event: message_start"), "{translated}");
        assert!(translated.contains("event: message_stop"), "{translated}");
        assert!(!translated.contains("keepalive"), "{translated}");
        assert!(receiver.await.is_ok());
    }

    #[cfg(unix)]
    mod local_serving {
        use std::collections::{BTreeMap, HashMap};
        use std::fmt::Write as _;
        use std::path::{Path, PathBuf};
        use std::sync::OnceLock;

        use serde_json::json;
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        use super::*;
        use crate::schemas::smart_auto_rules::SmartAutoRulesMode;
        use crate::services::fake_gh_cli::FakeGhCli;
        use crate::services::gh_cli::GhOutcome;
        use crate::services::local_serving::pool::LocalModelSnapshot;
        use crate::services::memory_credential_store::MemoryCredentialStore;
        use crate::services::smart_auto_rules::SmartAutoRulesStore;

        const PROFILE: &str = "mac";
        const REMOTE: &str = "openai";
        const CHAT_PATH: &str = "/chat/completions";
        const REPLY: &str = "local reply";
        fn fake_llama_server() -> &'static Path {
            static SERVER: OnceLock<PathBuf> = OnceLock::new();
            SERVER.get_or_init(|| {
                let executable = std::env::current_exe().unwrap();
                let deps_dir = executable.parent().unwrap();
                let candidate = deps_dir.parent().unwrap().join("test-local-server");
                if candidate.is_file() {
                    candidate
                } else {
                    deps_dir.join("test-local-server")
                }
            })
        }

        /// A `KIND=local` profile on a temp registry next to a remote profile. Its own pool logs
        /// to the temp dir, so no test writes into the hub's `logs/`.
        struct Fixture {
            dir: tempfile::TempDir,
            config: HubConfig,
            pool: LocalPool,
        }

        impl Fixture {
            fn new(rows: &[(&str, f64)], extra: &[(&str, &str)]) -> Fixture {
                let dir = tempfile::tempdir().unwrap();
                let models = dir.path().join("models");
                std::fs::create_dir_all(&models).unwrap();
                let mut registry = String::new();
                for (id, size_gb) in rows {
                    writeln!(registry, "{id}|org/{id}|{id}.gguf|{size_gb}|8192").unwrap();
                    std::fs::write(models.join(format!("{id}.gguf")), "x").unwrap();
                }
                std::fs::write(dir.path().join("registry.txt"), registry).unwrap();
                let at = |name: &str| dir.path().join(name).display().to_string();
                let mut vars: HashMap<String, String> = HashMap::from([
                    ("LLM_HUB_PROFILES".into(), format!("{PROFILE},{REMOTE}")),
                    ("LLM_HUB_MAC_KIND".into(), "local".into()),
                    ("LLM_HUB_MAC_REGISTRY".into(), at("registry.txt")),
                    ("LLM_HUB_MAC_MODELS_DIR".into(), at("models")),
                    ("LLM_HUB_MAC_HF_CACHE".into(), at("hf")),
                    (
                        "LLM_HUB_MAC_LLAMA_BIN".into(),
                        fake_llama_server().display().to_string(),
                    ),
                    ("LLM_HUB_MAC_START_TIMEOUT_SECS".into(), "20".into()),
                    ("LLM_HUB_READY_POLL_INTERVAL_MS".into(), "10".into()),
                    (
                        "LLM_HUB_OPENAI_BASE_URL".into(),
                        "http://127.0.0.1:9/v1".into(),
                    ),
                ]);
                for (key, value) in extra {
                    vars.insert(format!("LLM_HUB_MAC_{key}"), (*value).to_owned());
                }
                let config = HubConfig::from_map(&vars).unwrap();
                let pool = LocalPool::new(&config, dir.path().join("logs"));
                Fixture { dir, config, pool }
            }

            fn state(&self) -> AppState {
                AppState::with_seams(
                    self.config.clone(),
                    None,
                    Arc::new(MemoryCredentialStore::default()),
                    Arc::new(FakeGhCli::new(GhOutcome::Token("gho_test".into()))),
                )
                .unwrap()
            }

            fn profile(&self, name: &str) -> &ProfileConfig {
                self.config.profile(name).unwrap()
            }

            async fn acquire(&self, id: &str) -> Result<LocalModel, String> {
                LocalModel::acquire(&self.pool, self.profile(PROFILE), id).await
            }

            async fn lease(&self, id: &str) -> Lease {
                match self.acquire(id).await.unwrap() {
                    LocalModel::Leased(lease) => lease,
                    _ => panic!("{id} was not leased"),
                }
            }

            fn model(&self, id: &str) -> LocalModelSnapshot {
                self.pool
                    .snapshot()
                    .into_iter()
                    .find(|model| model.id == id)
                    .unwrap()
            }
        }

        async fn send_through(
            state: &AppState,
            profile: &ProfileConfig,
            api_base: &str,
            body: Value,
        ) -> reqwest::Response {
            let client = state.client(&profile.name).unwrap();
            let headers = HeaderMap::new();
            let upstream = UpstreamRequest {
                state,
                client: &client,
                profile,
                api_base: Some(api_base),
                method: &Method::POST,
                upstream_path: CHAT_PATH,
                headers: &headers,
                force_identity_encoding: true,
                timeout: Some(Duration::from_secs(10)),
                session_token: None,
                key: None,
            };
            upstream
                .send(Bytes::from(body.to_string()))
                .await
                .unwrap()
                .0
        }

        #[tokio::test]
        async fn a_send_whose_connection_closes_before_the_reply_is_sent_again() {
            use tokio::io::{AsyncReadExt, AsyncWriteExt};
            let fx = Fixture::new(&[], &[]);
            let state = fx.state();
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let api_base = format!("http://{}/v1", listener.local_addr().unwrap());
            let server = tokio::spawn(async move {
                let mut buffer = vec![0u8; 64 * 1024];
                let (mut closed, _) = listener.accept().await.unwrap();
                let _ = closed.read(&mut buffer).await;
                drop(closed);
                let (mut served, _) = listener.accept().await.unwrap();
                let _ = served.read(&mut buffer).await;
                served
                    .write_all(
                        b"HTTP/1.1 200 OK\r\ncontent-length: 2\r\nconnection: close\r\n\r\nok",
                    )
                    .await
                    .unwrap();
                served.shutdown().await.unwrap();
            });

            let response =
                send_through(&state, fx.profile(REMOTE), &api_base, json!({"model": "m"})).await;

            assert_eq!(response.status(), StatusCode::OK);
            assert_eq!(response.text().await.unwrap(), "ok");
            server.await.unwrap();
        }

        #[tokio::test]
        async fn a_refused_send_reports_the_whole_error_chain() {
            let fx = Fixture::new(&[], &[]);
            let state = fx.state();
            let client = state.client(REMOTE).unwrap();
            let headers = HeaderMap::new();
            let upstream = UpstreamRequest {
                state: &state,
                client: &client,
                profile: fx.profile(REMOTE),
                api_base: Some("http://127.0.0.1:1/v1"),
                method: &Method::POST,
                upstream_path: CHAT_PATH,
                headers: &headers,
                force_identity_encoding: true,
                timeout: Some(Duration::from_secs(10)),
                session_token: None,
                key: None,
            };

            let error = upstream.send(Bytes::from_static(b"{}")).await.unwrap_err();

            assert!(
                error.starts_with("connect error: error sending request for url"),
                "{error}"
            );
            assert!(
                error.contains("(http://127.0.0.1:1/v1/chat/completions): "),
                "{error}"
            );
        }

        #[tokio::test]
        async fn a_remote_profile_is_not_local_and_starts_nothing() {
            let fx = Fixture::new(&[("a", 1.0)], &[]);

            let outcome = LocalModel::acquire(&fx.pool, fx.profile(REMOTE), "a").await;

            assert!(matches!(outcome, Ok(LocalModel::NotLocal)));
            assert!(fx.pool.snapshot().is_empty());
        }

        #[tokio::test]
        async fn a_local_request_reaches_the_leased_process_and_releases_it_with_the_body() {
            let fx = Fixture::new(&[("a", 1.0)], &[]);
            let state = fx.state();
            let lease = fx.lease("a").await;
            let api_base = local_api_base(&lease);
            assert!(api_base.starts_with("http://127.0.0.1:") && api_base.ends_with("/v1"));

            let body = json!({"model": "a", "messages": []});
            let response = send_through(&state, fx.profile(PROFILE), &api_base, body).await;
            let response = hold_lease(response, lease);
            assert_eq!(fx.model("a").in_flight, 1);
            assert_eq!(response.status(), StatusCode::OK);

            let reply: Value = response.json().await.unwrap();
            assert_eq!(reply["choices"][0]["message"]["content"], REPLY);
            assert_eq!(fx.model("a").in_flight, 0);
            assert!(
                state.local_pool().snapshot().is_empty(),
                "the hub pool started nothing"
            );
            fx.pool.stop_all().await;
        }

        #[tokio::test]
        async fn a_local_stream_passes_through_and_holds_the_lease_until_it_ends() {
            let fx = Fixture::new(&[("a", 1.0)], &[]);
            let state = fx.state();
            let lease = fx.lease("a").await;
            let api_base = local_api_base(&lease);
            let body = json!({"model": "a", "stream": true, "messages": []});

            let response = send_through(&state, fx.profile(PROFILE), &api_base, body).await;
            let mut chunks = hold_lease(response, lease).bytes_stream();
            let mut text =
                String::from_utf8(chunks.next().await.unwrap().unwrap().to_vec()).unwrap();
            assert_eq!(
                fx.model("a").in_flight,
                1,
                "a streaming body holds the lease"
            );
            while let Some(chunk) = chunks.next().await {
                text.push_str(std::str::from_utf8(&chunk.unwrap()).unwrap());
            }

            assert!(
                text.contains("\"local\"") && text.contains("[DONE]"),
                "{text}"
            );
            assert_eq!(
                fx.model("a").in_flight,
                0,
                "the end of the body releases the lease"
            );
            fx.pool.stop_all().await;
        }

        #[tokio::test]
        async fn a_client_that_drops_a_stream_releases_the_lease() {
            let fx = Fixture::new(&[("a", 1.0)], &[]);
            let state = fx.state();
            let lease = fx.lease("a").await;
            let api_base = local_api_base(&lease);
            let body = json!({"model": "a", "stream": true, "messages": []});

            let response = send_through(&state, fx.profile(PROFILE), &api_base, body).await;
            let mut chunks = hold_lease(response, lease).bytes_stream();
            chunks.next().await.unwrap().unwrap();
            drop(chunks);

            assert_eq!(fx.model("a").in_flight, 0);
            fx.pool.stop_all().await;
        }

        #[tokio::test]
        async fn a_full_memory_budget_answers_503_and_a_failed_start_names_its_reason() {
            let fx = Fixture::new(
                &[("a", 4.0), ("b", 4.0), ("c", 4.0)],
                &[("MEMORY_GB", "10"), ("START_TIMEOUT_MS", "400")],
            );
            let held = (fx.lease("a").await, fx.lease("b").await);

            let LocalModel::NoRoom(message) = fx.acquire("c").await.unwrap() else {
                panic!("c started without room");
            };
            let reply = local_no_room(&message);
            assert_eq!(reply.status(), StatusCode::SERVICE_UNAVAILABLE);
            let body: Value = reply.json().await.unwrap();
            assert_eq!(body["error"]["type"], LOCAL_NO_ROOM_ERROR);
            assert!(
                body["error"]["message"]
                    .as_str()
                    .unwrap()
                    .contains("no room to start local model mac/c"),
                "{body}"
            );

            let missing = fx.acquire("nope").await.err().unwrap();
            assert!(
                missing.contains("not in the local model registry"),
                "{missing}"
            );
            drop(held);
            fx.pool.stop_all().await;
        }

        #[tokio::test]
        async fn a_local_model_that_cannot_start_fails_the_request_with_502() {
            let fx = Fixture::new(&[("a", 1.0)], &[]);
            std::fs::remove_file(fx.dir.path().join("models/a.gguf")).unwrap();
            let state = fx.state();
            let body = json!({"model": format!("{PROFILE}/a"), "messages": []});

            let error = attempt_loop(
                &state,
                Method::POST,
                "/v1/chat/completions",
                &HeaderMap::new(),
                Bytes::from(body.to_string()),
                RouteKind::OpenAi,
            )
            .await
            .unwrap_err();

            assert_eq!(error.status(), StatusCode::BAD_GATEWAY);
            assert!(
                error.message().contains("not on disk"),
                "{}",
                error.message()
            );
            assert!(
                state
                    .local_pool()
                    .snapshot()
                    .iter()
                    .all(|m| m.pid.is_none())
            );
        }

        #[tokio::test]
        async fn an_api_base_replaces_the_profile_base_url() {
            let upstream = MockServer::start().await;
            Mock::given(method("POST"))
                .and(path("/v1/chat/completions"))
                .respond_with(ResponseTemplate::new(200).set_body_json(json!({"ok": true})))
                .expect(1)
                .mount(&upstream)
                .await;
            let fx = Fixture::new(&[], &[]);
            let state = fx.state();
            let api_base = format!("{}/v1", upstream.uri());

            let response = send_through(&state, fx.profile(PROFILE), &api_base, json!({})).await;

            assert_eq!(response.status(), StatusCode::OK);
        }

        fn rules(json: Option<&str>) -> Arc<LoadedRules> {
            let dir = tempfile::tempdir().unwrap();
            SmartAutoRulesStore::open(dir.path(), json)
                .unwrap()
                .current()
        }

        fn eligible_ids(config: &HubConfig, rules: &LoadedRules) -> Vec<String> {
            let snapshot =
                crate::schemas::model_descriptor_snapshot::ModelDescriptorSnapshot::new(vec![
                    ModelDescriptor::for_test("mac/a"),
                    ModelDescriptor::for_test("openai/gpt"),
                ]);
            let selector = HubSelector::parse("hub/smart-auto-balance", &BTreeMap::new())
                .unwrap()
                .unwrap();
            let policy = hub_policy(config, rules, &selector, &SmartAutoHeaders::default());
            SmartAutoPool::eligible(&snapshot, &policy, "/v1/chat/completions", 0)
                .into_iter()
                .map(|descriptor| descriptor.qualified_id.clone())
                .collect()
        }

        #[test]
        fn smart_auto_leaves_local_models_out_unless_a_rule_allows_them() {
            let fx = Fixture::new(&[("a", 1.0)], &[]);

            assert_eq!(eligible_ids(&fx.config, &rules(None)), ["openai/gpt"]);
            let allowed = rules(Some(r#"{"allow":["mac/*"]}"#));
            assert_eq!(eligible_ids(&fx.config, &allowed), ["mac/a", "openai/gpt"]);
        }

        #[test]
        fn a_config_without_local_profiles_keeps_the_smart_auto_policy() {
            let config = HubConfig::from_map(&HashMap::from([
                ("LLM_HUB_PROFILES".to_owned(), "mac,openai".to_owned()),
                (
                    "LLM_HUB_MAC_BASE_URL".to_owned(),
                    "http://127.0.0.1:8080/v1".to_owned(),
                ),
                (
                    "LLM_HUB_OPENAI_BASE_URL".to_owned(),
                    "http://127.0.0.1:9/v1".to_owned(),
                ),
            ]))
            .unwrap();
            let rules = rules(None);
            let selector = HubSelector::parse("hub/smart-auto-balance", &BTreeMap::new())
                .unwrap()
                .unwrap();
            let caller = SmartAutoHeaders::default();

            let policy = hub_policy(&config, &rules, &selector, &caller);

            assert_eq!(
                policy,
                rules.layer(
                    SmartAutoRulesMode::default(),
                    &selector.policy,
                    &caller.policy
                )
            );
            assert_eq!(eligible_ids(&config, &rules), ["mac/a", "openai/gpt"]);
        }
    }
}

#[cfg(test)]
mod review_body_tests {
    use super::*;

    #[test]
    fn non_streaming_turns_streaming_off_and_drops_stream_options() {
        let body = Bytes::from_static(
            br#"{"model":"m1","stream":true,"stream_options":{"include_usage":true},"messages":[]}"#,
        );
        let value: Value = serde_json::from_slice(&non_streaming(body)).unwrap();
        assert_eq!(value["stream"], false);
        assert!(value.get("stream_options").is_none());
        assert_eq!(value["model"], "m1");
    }

    #[test]
    fn a_body_that_is_not_json_passes_through_unchanged() {
        let body = Bytes::from_static(b"not json");
        assert_eq!(non_streaming(body.clone()), body);
    }

    #[test]
    fn only_a_completed_solver_event_with_worker_and_attempt_is_tracked() {
        let mut event =
            SelectionEvent::new(SelectionStage::Solver, SelectionState::Selected, "alpha/m1");
        event.worker = Some("worker-a".to_owned());
        event.attempt = Some("attempt-1".to_owned());

        assert_eq!(
            completed_solver_attempt(&event, SelectionState::Completed),
            Some(("worker-a", "attempt-1"))
        );
        assert_eq!(
            completed_solver_attempt(&event, SelectionState::Cancelled),
            None
        );
        event.stage = SelectionStage::Judge;
        assert_eq!(
            completed_solver_attempt(&event, SelectionState::Completed),
            None
        );
        event.stage = SelectionStage::Solver;
        event.worker = None;
        assert_eq!(
            completed_solver_attempt(&event, SelectionState::Completed),
            None
        );
    }

    #[test]
    fn prompt_shape_recorded_for_messages_and_chat_completions_only() {
        assert!(records_prompt_shape(RouteKind::Anthropic, "/v1/messages"));
        assert!(records_prompt_shape(
            RouteKind::OpenAi,
            "/v1/chat/completions"
        ));
        assert!(records_prompt_shape(RouteKind::OpenAi, "/chat/completions"));
        assert!(!records_prompt_shape(RouteKind::OpenAi, "/v1/responses"));
        assert!(!records_prompt_shape(RouteKind::OpenAi, "/v1/embeddings"));
    }

    #[test]
    fn responses_endpoints_match_with_or_without_the_v1_prefix() {
        assert!(is_responses_endpoint("/responses"));
        assert!(is_responses_endpoint("/v1/responses"));
        assert!(!is_responses_endpoint("/v1/chat/completions"));
        assert!(!is_responses_endpoint("/v1/messages"));
    }

    #[test]
    fn review_outcome_code_judges_only_a_review_that_ran() {
        assert_eq!(
            review_outcome_code(true, false),
            Some(OutcomeCode::ReviewRejected)
        );
        assert_eq!(
            review_outcome_code(false, false),
            Some(OutcomeCode::ReviewPassed)
        );
        assert_eq!(review_outcome_code(false, true), None);
    }

    #[test]
    fn review_failed_events_name_the_reason() {
        assert_eq!(review_failed_reason("timeout"), "review_failed: timeout");
    }
}

#[cfg(test)]
mod attempt_identity_tests {
    use super::*;
    use crate::schemas::model_descriptor::ModelDescriptor;
    use std::collections::HashMap;

    fn chat_ok() -> wiremock::ResponseTemplate {
        wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "choices": [{"message": {"role": "assistant", "content": "ok"}}],
            "usage": {"prompt_tokens": 1, "completion_tokens": 1}
        }))
    }

    fn two_key_state(
        base: &str,
        keys: &[&str],
        extra: &[(&str, &str)],
    ) -> (AppState, tempfile::TempDir) {
        let mut vars = HashMap::from([
            ("LLM_HUB_PROFILES".to_string(), "gem".to_string()),
            ("LLM_HUB_GEM_BASE_URL".into(), format!("{base}/v1")),
            ("LLM_HUB_GEM_PROVIDER".into(), "gemini".into()),
            ("LLM_HUB_GEM_API_KEY".into(), keys[0].into()),
        ]);
        for (n, key) in keys.iter().enumerate().skip(1) {
            vars.insert(format!("LLM_HUB_GEM_API_KEY_{}", n + 1), (*key).into());
        }
        vars.extend(
            extra
                .iter()
                .map(|(k, v)| ((*k).to_string(), (*v).to_string())),
        );
        let dir = tempfile::tempdir().unwrap();
        let state = AppState::new_in(
            HubConfig::from_map(&vars).unwrap(),
            None,
            crate::HubRuntime::in_dir(dir.path(), HashMap::new()),
        )
        .unwrap();
        state.set_model_descriptors(vec![ModelDescriptor::for_test("gem/m")]);
        (state, dir)
    }

    async fn chat(state: &AppState, headers: &HeaderMap) -> Result<Response, AppError> {
        attempt_loop(
            state,
            Method::POST,
            "/v1/chat/completions",
            headers,
            Bytes::from(r#"{"model":"gem/m","messages":[{"role":"user","content":"hi"}]}"#),
            RouteKind::OpenAi,
        )
        .await
    }

    #[tokio::test]
    async fn smart_auto_reaches_a_profile_excluded_model_only_with_the_filters_off() {
        use wiremock::matchers::{body_partial_json, method, path};
        use wiremock::{Mock, MockServer};

        let upstream = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/v1/chat/completions"))
            .and(body_partial_json(serde_json::json!({"model": "big"})))
            .respond_with(chat_ok())
            .mount(&upstream)
            .await;
        let (state, _dir) = two_key_state(
            &upstream.uri(),
            &["key-a"],
            &[("LLM_HUB_GEM_EXCLUDE_MODELS", "big")],
        );
        state.set_model_descriptors(vec![
            ModelDescriptor::for_test("gem/m"),
            ModelDescriptor::for_test("gem/big"),
        ]);
        let send = |model: &str| {
            let body = serde_json::json!({
                "model": model,
                "messages": [{"role": "user", "content": "hi"}]
            });
            let state = state.clone();
            async move {
                attempt_loop(
                    &state,
                    Method::POST,
                    "/v1/chat/completions",
                    &HeaderMap::new(),
                    Bytes::from(body.to_string()),
                    RouteKind::OpenAi,
                )
                .await
            }
        };

        state
            .smart_auto_rules()
            .replace(br#"{"include":["gem/big"]}"#)
            .unwrap();
        assert!(send("hub/smart-auto-fast").await.is_err());
        state
            .smart_auto_rules()
            .replace(br#"{"include":["gem/big"],"use_profile_filters":false}"#)
            .unwrap();
        let response = send("hub/smart-auto-fast").await.unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        assert!(
            send("gem/big").await.is_err(),
            "direct requests stay filtered"
        );
        assert_eq!(upstream.received_requests().await.unwrap().len(), 1);
    }

    #[tokio::test]
    async fn the_request_is_sent_with_the_key_the_quota_store_approved() {
        use wiremock::matchers::{header, method, path};
        use wiremock::{Mock, MockServer};

        let upstream = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/v1/chat/completions"))
            .and(header("authorization", "Bearer key-b"))
            .respond_with(chat_ok())
            .mount(&upstream)
            .await;
        let (state, _dir) = two_key_state(&upstream.uri(), &["key-a", "key-b"], &[]);
        state.quota().note_key("gem", 0);
        state.quota().observe_error(
            "gem",
            "m",
            429,
            &HeaderMap::new(),
            Some(&serde_json::json!({"error": {"details": [{"retryDelay": "600s"}]}})),
            crate::services::store::now_ms(),
        );

        let response = chat(&state, &HeaderMap::new()).await.unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(upstream.received_requests().await.unwrap().len(), 1);
    }

    #[tokio::test]
    async fn a_quota_wait_longer_than_the_deadline_answers_504_without_an_attempt() {
        use wiremock::matchers::method;
        use wiremock::{Mock, MockServer};

        let upstream = MockServer::start().await;
        Mock::given(method("POST"))
            .respond_with(chat_ok())
            .mount(&upstream)
            .await;
        let (state, _dir) = two_key_state(&upstream.uri(), &["key-a"], &[]);
        state.quota().note_key("gem", 0);
        state.quota().observe_error(
            "gem",
            "m",
            429,
            &HeaderMap::new(),
            Some(&serde_json::json!({"error": {"details": [{"retryDelay": "2s"}]}})),
            crate::services::store::now_ms(),
        );
        let mut headers = HeaderMap::new();
        headers.insert(
            crate::consts::HEADER_DEADLINE_MS,
            HeaderValue::from_static("100"),
        );

        let started = Instant::now();
        let error = chat(&state, &headers).await.err().unwrap();
        assert!(started.elapsed() < Duration::from_secs(1));
        assert!(format!("{error:?}").contains("deadline"), "{error:?}");
        assert!(upstream.received_requests().await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn a_slow_upstream_is_cut_at_the_deadline() {
        use wiremock::matchers::method;
        use wiremock::{Mock, MockServer};

        let upstream = MockServer::start().await;
        Mock::given(method("POST"))
            .respond_with(chat_ok().set_delay(Duration::from_secs(2)))
            .mount(&upstream)
            .await;
        let (state, _dir) = two_key_state(&upstream.uri(), &["key-a"], &[]);
        let mut headers = HeaderMap::new();
        headers.insert(
            crate::consts::HEADER_DEADLINE_MS,
            HeaderValue::from_static("100"),
        );

        let started = Instant::now();
        let error = chat(&state, &headers).await.err().unwrap();
        assert!(started.elapsed() < Duration::from_secs(1));
        assert!(format!("{error:?}").contains("deadline"), "{error:?}");
    }

    #[test]
    fn terminal_health_rewards_only_complete_streams_and_penalizes_read_errors() {
        let (state, _dir) = two_key_state("http://127.0.0.1:9", &["key-a"], &[]);
        let model = ModelId::parse("gem/m").unwrap();
        let endpoint = "/v1/chat/completions";
        let cooled = |state: &AppState| {
            state
                .model_health()
                .view(endpoint, Instant::now())
                .cooled
                .contains("gem/m")
        };
        note_terminal_health(&state, &model, endpoint, 200, UpstreamEnd::Open);
        note_terminal_health(&state, &model, endpoint, 200, UpstreamEnd::Cutoff);
        assert!(!cooled(&state));
        note_terminal_health(&state, &model, endpoint, 200, UpstreamEnd::Error);
        assert!(cooled(&state));
        note_terminal_health(&state, &model, endpoint, 200, UpstreamEnd::Complete);
        assert!(!cooled(&state));
        note_terminal_health(&state, &model, endpoint, 500, UpstreamEnd::Error);
        assert!(!cooled(&state));
    }

    #[test]
    fn an_operator_cutoff_has_its_own_stop_cause() {
        assert!(matches!(
            stop_cause_of(UpstreamEnd::Cutoff),
            Some(StopCause::OperatorCutoff)
        ));
        assert!(matches!(
            stop_cause_of(UpstreamEnd::Open),
            Some(StopCause::ClientDisconnect)
        ));
        assert!(matches!(
            stop_cause_of(UpstreamEnd::Error),
            Some(StopCause::ProviderError)
        ));
        assert!(stop_cause_of(UpstreamEnd::Complete).is_none());
    }

    #[tokio::test]
    async fn a_200_stream_cut_mid_read_penalizes_health_and_keeps_usage() {
        use tokio::io::AsyncWriteExt;
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let (mut sock, _) = listener.accept().await.unwrap();
            let mut buf = [0u8; 4096];
            let _ = tokio::io::AsyncReadExt::read(&mut sock, &mut buf).await;
            let chunk = "data: {\"choices\":[{\"delta\":{\"content\":\"hi\"}}],\"usage\":{\"prompt_tokens\":7,\"completion_tokens\":3}}\n\n";
            let head = format!(
                "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\ncontent-length: {}\r\n\r\n{chunk}",
                chunk.len() + 5000
            );
            sock.write_all(head.as_bytes()).await.unwrap();
            sock.flush().await.unwrap();
            drop(sock);
        });
        let (state, _dir) = two_key_state(&format!("http://{addr}"), &["key-a"], &[]);
        let response = attempt_loop(
            &state,
            Method::POST,
            "/v1/chat/completions",
            &HeaderMap::new(),
            Bytes::from(
                r#"{"model":"gem/m","stream":true,"messages":[{"role":"user","content":"hi"}]}"#,
            ),
            RouteKind::OpenAi,
        )
        .await
        .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let _ = axum::body::to_bytes(response.into_body(), usize::MAX).await;
        let mut seen = false;
        for _ in 0..100 {
            let o = state.stats().snapshot("all", false).overview;
            if o.requests == 1 {
                seen = true;
                assert_eq!((o.tokens_in, o.tokens_out), (7, 3));
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        assert!(seen, "outcome was never recorded");
        let cooled = state
            .model_health()
            .view("/v1/chat/completions", Instant::now())
            .cooled
            .contains("gem/m");
        assert!(
            cooled,
            "a mid-stream read failure must count against health"
        );
    }

    #[tokio::test]
    async fn an_alias_resolves_before_routing_and_the_upstream_sees_the_target() {
        use wiremock::matchers::{body_partial_json, method, path};
        use wiremock::{Mock, MockServer};

        let upstream = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/v1/chat/completions"))
            .and(body_partial_json(serde_json::json!({"model": "m"})))
            .respond_with(chat_ok())
            .mount(&upstream)
            .await;
        let (state, _dir) = alias_state(&upstream.uri(), "opus", "gem/m");

        assert_eq!(state.resolve_alias("opus").as_deref(), Some("gem/m"));
        assert_eq!(
            state.resolve_alias("opus[1m]").as_deref(),
            Some("gem/m[1m]")
        );
        assert_eq!(state.resolve_alias("gem/m"), None);

        let response = attempt_loop(
            &state,
            Method::POST,
            "/v1/chat/completions",
            &HeaderMap::new(),
            Bytes::from(r#"{"model":"opus","messages":[{"role":"user","content":"hi"}]}"#),
            RouteKind::OpenAi,
        )
        .await
        .unwrap();

        assert_eq!(response.status(), StatusCode::OK);
        let requests = upstream.received_requests().await.unwrap();
        assert_eq!(requests.len(), 1);
        let sent: Value = serde_json::from_slice(&requests[0].body).unwrap();
        assert_eq!(sent["model"], "m");
    }

    #[tokio::test]
    async fn an_oversized_request_that_names_an_alias_is_rejected() {
        let (state, _dir) = alias_state("http://127.0.0.1:9", "opus", "gem/m");

        let result = passthrough_oversized(
            &state,
            Method::POST,
            "/v1/chat/completions",
            &HeaderMap::new(),
            Bytes::from_static(br#"{"model":"opus","messages":["#),
            Body::empty().into_data_stream(),
        )
        .await;

        assert!(
            matches!(result, Err(AppError::BadRequest(message)) if message.contains("\"opus\""))
        );
    }

    fn alias_state(base: &str, alias: &str, target: &str) -> (AppState, tempfile::TempDir) {
        use crate::schemas::alias_record::AliasRecord;
        use crate::services::store::Store;

        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("hub.db");
        let store = Store::open("sqlite", Some(db.to_str().unwrap())).unwrap();
        store
            .insert_alias(&AliasRecord {
                name: alias.to_owned(),
                target: target.to_owned(),
                created_ms: 1,
                updated_ms: 1,
            })
            .unwrap();
        let vars: HashMap<String, String> = HashMap::from([
            ("LLM_HUB_PROFILES".to_string(), "gem".to_string()),
            ("LLM_HUB_GEM_BASE_URL".into(), format!("{base}/v1")),
            ("LLM_HUB_GEM_PROVIDER".into(), "gemini".into()),
            ("LLM_HUB_GEM_API_KEY".into(), "key-a".into()),
        ]);
        let state = AppState::new_in(
            HubConfig::from_map(&vars).unwrap(),
            Some(store),
            crate::HubRuntime::in_dir(dir.path(), HashMap::new()),
        )
        .unwrap();
        state.set_model_descriptors(vec![ModelDescriptor::for_test(target)]);
        (state, dir)
    }
}
