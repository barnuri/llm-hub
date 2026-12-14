//! Free-provider status and refresh for the `free/*` groups.

use axum::Json;
use axum::extract::State;
use axum::http::StatusCode;
use serde::Deserialize;
use serde_json::{Value, json};
use utoipa::ToSchema;

use crate::dependencies::state::AppState;
use crate::schemas::error_body::ErrorBody;
use crate::services::free_status::FreeStatus;

#[utoipa::path(get, path = "/api/free/status", tag = "providers", summary = "Free provider status", responses((status = 200, description = "Per free provider: key present, cooldown, quota left and models, plus whether free/auto and free/private can serve", body = Object), (status = 401, description = "Missing or invalid hub key.", body = ErrorBody)))]
pub async fn free_status(State(state): State<AppState>) -> Json<Value> {
    Json(FreeStatus::report(&state))
}

#[utoipa::path(post, path = "/api/free/refresh", tag = "providers", summary = "Refresh free provider models", responses((status = 200, description = "Free provider status after every upstream model list was fetched again", body = Object), (status = 401, description = "Missing or invalid hub key.", body = ErrorBody)))]
pub async fn free_refresh(State(state): State<AppState>) -> Json<Value> {
    crate::routes::models::refresh_models(&state).await;
    Json(FreeStatus::report(&state))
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
}
