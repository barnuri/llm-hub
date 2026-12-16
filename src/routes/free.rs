//! Free-provider status and refresh for the `free/*` groups.

use axum::Json;
use axum::body::Bytes;
use axum::extract::State;
use axum::http::StatusCode;
use serde::Deserialize;
use serde_json::{Value, json};
use utoipa::ToSchema;

use crate::dependencies::state::AppState;
use crate::schemas::error_body::ErrorBody;
use crate::services::free_status::FreeStatus;
use crate::services::smart_auto_benchmarks::{BenchOrigin, SmartAutoBenchmarks};
use crate::utils::atomic_write::write_atomically;

#[utoipa::path(get, path = "/api/free/status", tag = "providers", summary = "Free provider status", responses((status = 200, description = "Per free provider: key present, cooldown, quota left and models, plus whether free/auto and free/private can serve", body = Object), (status = 401, description = "Missing or invalid hub key.", body = ErrorBody)))]
pub async fn free_status(State(state): State<AppState>) -> Json<Value> {
    Json(FreeStatus::report(&state))
}

#[utoipa::path(post, path = "/api/free/refresh", tag = "providers", summary = "Refresh free provider models", responses((status = 200, description = "Free provider status after every upstream model list was fetched again", body = Object), (status = 401, description = "Missing or invalid hub key.", body = ErrorBody)))]
pub async fn free_refresh(State(state): State<AppState>) -> Json<Value> {
    crate::routes::models::refresh_models(&state).await;
    poll_quota(&state).await;
    Json(FreeStatus::report(&state))
}

/// Request body of `POST /api/free/probe`.
#[derive(Debug, Default, Deserialize, ToSchema)]
pub struct FreeProbeInput {
    /// A free provider name such as `zai`. Omit it to probe every keyed provider.
    #[serde(default)]
    pub provider: Option<String>,
}

#[utoipa::path(post, path = "/api/free/probe", tag = "providers", summary = "Probe the models of the keyed free providers now", request_body(content = FreeProbeInput, content_type = "application/json"), responses((status = 202, description = "The passes started in the background. Read the verdicts from /api/free/status.", body = Object), (status = 400, description = "Unknown provider.", body = ErrorBody), (status = 401, description = "Missing or invalid hub key.", body = ErrorBody)))]
pub async fn free_probe(
    State(state): State<AppState>,
    input: Option<Json<FreeProbeInput>>,
) -> Result<(StatusCode, Json<Value>), (StatusCode, Json<Value>)> {
    let provider = input.and_then(|Json(body)| body.provider);
    if let Some(name) = provider.as_deref()
        && crate::services::provider_presets::find(name).is_none()
    {
        return Err((
            StatusCode::BAD_REQUEST,
            Json(
                json!({ "error": { "message": format!("unknown provider: {name}"), "type": "invalid_request_error" } }),
            ),
        ));
    }
    let started = crate::services::model_prober::start_now(&state, provider.as_deref());
    Ok((StatusCode::ACCEPTED, Json(json!({ "started": started }))))
}

/// Request body of `PUT /api/free/order`.
#[derive(Debug, Deserialize, ToSchema)]
pub struct FreeOrderInput {
    pub order: Vec<String>,
}

#[utoipa::path(get, path = "/api/free/order", tag = "providers", summary = "Order the free groups try providers in", responses((status = 200, description = "Saved provider names, first is tried first; empty means the built-in order", body = Object), (status = 401, description = "Missing or invalid hub key.", body = ErrorBody)))]
pub async fn free_order(State(state): State<AppState>) -> Json<Value> {
    Json(json!({ "order": state.free_order().current() }))
}

#[utoipa::path(put, path = "/api/free/order", tag = "providers", summary = "Save the order of the free providers", request_body(content = FreeOrderInput, content_type = "application/json"), responses((status = 200, description = "Saved", body = Object), (status = 400, description = "Unknown or repeated provider.", body = ErrorBody), (status = 401, description = "Missing or invalid hub key.", body = ErrorBody)))]
pub async fn set_free_order(
    State(state): State<AppState>,
    Json(input): Json<FreeOrderInput>,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    state.free_order().save(&input.order).map_err(|message| {
        (
            StatusCode::BAD_REQUEST,
            Json(json!({ "error": { "message": message, "type": "invalid_request_error" } })),
        )
    })?;
    Ok(Json(json!({ "order": state.free_order().current() })))
}

/// Reads the usage endpoint of every `OpenRouter` key and stores what it reports.
pub(crate) async fn poll_quota(state: &AppState) {
    let config = state.config();
    for profile in config
        .profiles
        .iter()
        .filter(|p| p.enabled && p.provider.as_deref() == Some("openrouter"))
    {
        let Some(client) = state.client(&profile.name) else {
            continue;
        };
        for (index, key) in profile.keys().iter().enumerate() {
            let url = format!("{}/key", profile.base_url.trim_end_matches('/'));
            let Ok(response) = client.get(url).bearer_auth(key).send().await else {
                continue;
            };
            if !response.status().is_success() {
                continue;
            }
            let Ok(body) = response.json::<Value>().await else {
                continue;
            };
            let now = crate::services::store::now_ms();
            let windows = crate::services::quota::parse_openrouter_key(&body, now);
            state
                .quota()
                .observe_poll(&profile.name, index, windows, now);
        }
    }
}

#[utoipa::path(post, path = "/api/free/quota/poll", tag = "providers", summary = "Poll provider quota endpoints", responses((status = 200, description = "Free provider status after the provider usage endpoints (OpenRouter key) were read", body = Object), (status = 401, description = "Missing or invalid hub key.", body = ErrorBody)))]
pub async fn free_quota_poll(State(state): State<AppState>) -> Json<Value> {
    poll_quota(&state).await;
    Json(FreeStatus::report(&state))
}

/// Request body of `PUT /api/free/quota/test-limit`.
#[derive(Debug, Deserialize, ToSchema)]
pub struct QuotaTestLimit {
    pub provider: String,
    pub model: String,
    /// Requests per minute; `null` removes the test limit.
    pub per_minute: Option<u64>,
}

#[utoipa::path(put, path = "/api/free/quota/test-limit", tag = "providers", summary = "Cap one model for a live quota proof", request_body(content = QuotaTestLimit, content_type = "application/json"), responses((status = 200, description = "Saved. Never a default: it only simulates exhaustion without calling the provider more often.", body = Object), (status = 401, description = "Missing or invalid hub key.", body = ErrorBody)))]
pub async fn set_quota_test_limit(
    State(state): State<AppState>,
    Json(input): Json<QuotaTestLimit>,
) -> Json<Value> {
    state
        .quota()
        .set_test_limit(&input.provider, &input.model, input.per_minute);
    Json(
        json!({ "provider": input.provider, "model": input.model, "per_minute": input.per_minute }),
    )
}

#[utoipa::path(get, path = "/api/rankings", tag = "providers", summary = "Model rankings", responses((status = 200, description = "Per hub model: each source score (0..100 with source, metric, date, age), the composite Smart Auto routes by, and the rank; plus source status and the hub models no leaderboard matched", body = Object), (status = 401, description = "Missing or invalid hub key.", body = ErrorBody)))]
pub async fn rankings(State(state): State<AppState>) -> Json<Value> {
    let models = crate::routes::models::enabled_models(&state).await;
    let ids: Vec<String> = models["data"]
        .as_array()
        .map(|list| {
            list.iter()
                .filter_map(|m| m["id"].as_str().map(str::to_owned))
                .collect()
        })
        .unwrap_or_default();
    let doc: Value =
        serde_json::from_str(&SmartAutoBenchmarks::active_text()).unwrap_or_else(|_| json!({}));
    let mut out = crate::services::rankings::build(&doc, &ids, chrono::Utc::now().date_naive());
    let (origin, _, _) = SmartAutoBenchmarks::status();
    out["origin"] = json!(match origin {
        BenchOrigin::Embedded => "embedded",
        BenchOrigin::Override => "override",
    });
    Json(out)
}

#[utoipa::path(get, path = "/api/benchmarks", tag = "providers", summary = "Benchmark data in use", responses((status = 200, description = "Where the ranking data of this process came from (embedded or override), its generated date and model count", body = Object), (status = 401, description = "Missing or invalid hub key.", body = ErrorBody)))]
pub async fn benchmarks_status() -> Json<Value> {
    let (origin, generated, models) = SmartAutoBenchmarks::status();
    Json(json!({
        "origin": match origin { BenchOrigin::Embedded => "embedded", BenchOrigin::Override => "override" },
        "generated": generated,
        "models": models,
    }))
}

#[utoipa::path(put, path = "/api/benchmarks", tag = "providers", summary = "Replace the benchmark data", request_body(content = Object, content_type = "application/json"), responses((status = 200, description = "Saved in the data directory. The hub reads it at its next start.", body = Object), (status = 400, description = "Not JSON, or no model carries a source and a fetch date.", body = ErrorBody), (status = 401, description = "Missing or invalid hub key.", body = ErrorBody), (status = 500, description = "The file could not be written.", body = ErrorBody)))]
pub async fn set_benchmarks(body: Bytes) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    let error = |status: StatusCode, message: String| {
        (
            status,
            Json(json!({ "error": { "message": message, "type": "invalid_request_error" } })),
        )
    };
    let text =
        std::str::from_utf8(&body).map_err(|e| error(StatusCode::BAD_REQUEST, e.to_string()))?;
    let models =
        SmartAutoBenchmarks::validate(text).map_err(|m| error(StatusCode::BAD_REQUEST, m))?;
    let path = SmartAutoBenchmarks::override_path().ok_or_else(|| {
        error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "no data directory is configured".to_owned(),
        )
    })?;
    write_atomically(&path, &body)
        .map_err(|e| error(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
    Ok(Json(
        json!({ "saved": true, "models": models, "applies": "at the next hub start" }),
    ))
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;

    use serde_json::json;
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    use super::*;

    fn state_for(base: &str) -> AppState {
        let vars: HashMap<String, String> = [
            ("LLM_HUB_PROFILES", "groq"),
            ("LLM_HUB_GROQ_BASE_URL", base),
            ("LLM_HUB_GROQ_API_KEY", "k"),
            ("LLM_HUB_GROQ_PROVIDER", "groq"),
            ("LLM_HUB_GROQ_DATA_POLICY", "no-train"),
        ]
        .iter()
        .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
        .collect();
        let config = crate::configs::HubConfig::from_map(&vars).unwrap();
        let dir = tempfile::tempdir().unwrap().keep();
        let runtime = crate::HubRuntime::in_dir(&dir, vars);
        AppState::new_in(config, None, runtime).unwrap()
    }

    #[tokio::test]
    async fn benchmarks_status_reports_the_embedded_table() {
        let Json(body) = benchmarks_status().await;
        assert!(body["models"].as_u64().unwrap() > 20);
        assert!(body["origin"] == "embedded" || body["origin"] == "override");
    }

    #[tokio::test]
    async fn rankings_reports_sources_and_lists_models() {
        let state = state_for("http://127.0.0.1:9/v1");
        let Json(body) = rankings(State(state)).await;
        assert!(body["sources"].as_array().unwrap().len() >= 5);
        assert!(body["models"].is_array());
        assert!(body["unmatched"].is_array());
        assert!(body["origin"] == "embedded" || body["origin"] == "override");
    }

    #[tokio::test]
    async fn benchmarks_put_refuses_bad_data() {
        let not_json = set_benchmarks(Bytes::from_static(b"nope"))
            .await
            .unwrap_err();
        assert_eq!(not_json.0, StatusCode::BAD_REQUEST);
        let empty = set_benchmarks(Bytes::from_static(br#"{"models":[]}"#))
            .await
            .unwrap_err();
        assert_eq!(empty.0, StatusCode::BAD_REQUEST);
        let bytes = Bytes::from_static(&[0xff, 0xfe]);
        assert_eq!(
            set_benchmarks(bytes).await.unwrap_err().0,
            StatusCode::BAD_REQUEST
        );
    }

    #[tokio::test]
    async fn probe_rejects_an_unknown_provider_and_accepts_a_known_one() {
        let state = state_for("http://127.0.0.1:9/v1");

        let bad = free_probe(
            State(state.clone()),
            Some(Json(FreeProbeInput {
                provider: Some("nope".into()),
            })),
        )
        .await
        .unwrap_err();
        assert_eq!(bad.0, StatusCode::BAD_REQUEST);

        let (status, Json(body)) = free_probe(State(state.clone()), None).await.unwrap();
        assert_eq!(status, StatusCode::ACCEPTED);
        assert!(body["started"].is_array());
    }

    #[tokio::test]
    async fn order_saves_and_rejects_an_unknown_provider() {
        let state = state_for("http://127.0.0.1:9/v1");

        let Json(saved) = set_free_order(
            State(state.clone()),
            Json(FreeOrderInput {
                order: vec!["zai".into(), "groq".into()],
            }),
        )
        .await
        .unwrap();
        assert_eq!(saved["order"], json!(["zai", "groq"]));
        let Json(read) = free_order(State(state.clone())).await;
        assert_eq!(read["order"], json!(["zai", "groq"]));
        let bad = set_free_order(
            State(state),
            Json(FreeOrderInput {
                order: vec!["nope".into()],
            }),
        )
        .await
        .unwrap_err();
        assert_eq!(bad.0, StatusCode::BAD_REQUEST);
    }

    #[tokio::test]
    async fn status_reports_every_preset_before_any_refresh() {
        let state = state_for("http://127.0.0.1:9/v1");

        let Json(body) = free_status(State(state)).await;

        let groq = &body["providers"]
            .as_array()
            .unwrap()
            .iter()
            .find(|row| row["provider"] == "groq")
            .unwrap()
            .clone();
        assert_eq!(groq["has_key"], true);
        assert_eq!(groq["models"], json!([]));
    }

    #[tokio::test]
    async fn refresh_fetches_models_again_and_lists_them_in_the_status() {
        let upstream = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/v1/models"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "data": [{"id": "llama-3.3-70b-versatile"}]
            })))
            .mount(&upstream)
            .await;
        let state = state_for(&format!("{}/v1", upstream.uri()));

        let Json(body) = free_refresh(State(state)).await;

        let groq = body["providers"]
            .as_array()
            .unwrap()
            .iter()
            .find(|row| row["provider"] == "groq")
            .unwrap();
        assert_eq!(groq["models"], json!(["groq/llama-3.3-70b-versatile"]));
        assert_eq!(groq["state"], "ready");
        assert_eq!(body["groups"]["free/private"]["ready"], true);
    }

    #[tokio::test]
    async fn quota_poll_stores_the_openrouter_key_usage() {
        let upstream = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/key"))
            .respond_with(ResponseTemplate::new(200).set_body_json(
                json!({"data": {"limit": 10.0, "usage": 4.0, "is_free_tier": false}}),
            ))
            .mount(&upstream)
            .await;
        let vars: HashMap<String, String> = [
            ("LLM_HUB_PROFILES", "openrouter"),
            ("LLM_HUB_OPENROUTER_BASE_URL", upstream.uri().as_str()),
            ("LLM_HUB_OPENROUTER_API_KEY", "k"),
            ("LLM_HUB_OPENROUTER_PROVIDER", "openrouter"),
        ]
        .iter()
        .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
        .collect();
        let config = crate::configs::HubConfig::from_map(&vars).unwrap();
        let dir = tempfile::tempdir().unwrap().keep();
        let runtime = crate::HubRuntime::in_dir(&dir, vars);
        let state = AppState::new_in(config, None, runtime).unwrap();
        let Json(body) = free_quota_poll(State(state)).await;
        let row = &body["quota"][0];
        assert_eq!(row["profile"], "openrouter");
        assert_eq!(row["windows"][0]["remaining"], 6000);
        assert_eq!(row["windows"][0]["confidence"], "published");
    }

    #[tokio::test]
    async fn the_test_limit_route_sets_and_clears_a_cap() {
        let state = state_for("http://127.0.0.1:1");
        let input = || QuotaTestLimit {
            provider: "groq".into(),
            model: "m".into(),
            per_minute: Some(1),
        };
        let Json(body) = set_quota_test_limit(State(state.clone()), Json(input())).await;
        assert_eq!(body["per_minute"], 1);
        let now = crate::services::store::now_ms();
        assert!(state.quota().count_test_request("groq", "m", now));
        let clear = QuotaTestLimit {
            per_minute: None,
            ..input()
        };
        let _ = set_quota_test_limit(State(state.clone()), Json(clear)).await;
        assert!(!state.quota().count_test_request("groq", "m", now));
    }
}
