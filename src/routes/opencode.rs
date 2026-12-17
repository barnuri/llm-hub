use std::num::NonZeroU64;

use axum::Json;
use axum::extract::{Path, Query, State};
use axum::http::HeaderMap;
use serde_json::Value;

use crate::configs::OpencodeContextCaps;
use crate::dependencies::state::AppState;
use crate::routes::models::{ProfilesQuery, available_models};
use crate::schemas::error_body::ErrorBody;
use crate::schemas::launch::profile_filter::ProfileFilter;
use crate::services::opencode_catalog;

/// The catalog consumed by `OpenCode`'s built-in models.dev loader.
#[utoipa::path(get, path = "/api/opencode/experimental/v2.0/api.json", tag = "models", summary = "OpenCode model catalog", params(ProfilesQuery), responses((status = 200, description = "Hub models in models.dev v2 format, without credentials.", body = Object), (status = 401, description = "Missing or invalid hub key.", body = ErrorBody)))]
pub async fn catalog(
    State(state): State<AppState>,
    Query(query): Query<ProfilesQuery>,
    headers: HeaderMap,
) -> Json<Value> {
    let caps = state.config().opencode_context_caps.clone();
    render(&state, &query, &headers, &caps).await
}

/// The catalog with an input limit for windows above 800,000 tokens, chosen by the client in the path.
#[utoipa::path(get, path = "/api/opencode/window-cap/{tokens}/experimental/v2.0/api.json", tag = "models", summary = "OpenCode model catalog with an input window cap", params(("tokens" = u64, Path, description = "Input limit for models whose context exceeds 800,000 tokens. It overrides LLM_HUB_OPENCODE_WINDOW_CAP."), ProfilesQuery), responses((status = 200, description = "Hub models in models.dev v2 format, without credentials.", body = Object), (status = 400, description = "tokens is not a positive whole number."), (status = 401, description = "Missing or invalid hub key.", body = ErrorBody)))]
pub async fn catalog_with_window_cap(
    State(state): State<AppState>,
    Path(tokens): Path<NonZeroU64>,
    Query(query): Query<ProfilesQuery>,
    headers: HeaderMap,
) -> Json<Value> {
    let caps = state
        .config()
        .opencode_context_caps
        .clone()
        .with_window_cap(tokens);
    render(&state, &query, &headers, &caps).await
}

async fn render(
    state: &AppState,
    query: &ProfilesQuery,
    headers: &HeaderMap,
    caps: &OpencodeContextCaps,
) -> Json<Value> {
    let mut payload = available_models(state).await;
    ProfileFilter::from_request(query.profiles.as_deref(), headers).retain_models(&mut payload);
    let base_url = base_url(headers, state.config().port);
    Json(opencode_catalog::render(&payload, caps, &base_url))
}

/// The `/v1` address at which the client reached this catalog: the request `Host`, with the scheme
/// from `X-Forwarded-Proto` behind a proxy.
fn base_url(headers: &HeaderMap, port: u16) -> String {
    let header = |name: &str| {
        headers
            .get(name)
            .and_then(|value| value.to_str().ok())
            .filter(|value| !value.is_empty())
    };
    let scheme = header("x-forwarded-proto").unwrap_or("http");
    let host = header(axum::http::header::HOST.as_str())
        .map_or_else(|| format!("localhost:{port}"), str::to_owned);
    format!("{scheme}://{host}/v1")
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;
    use std::sync::Arc;

    use super::*;
    use crate::configs::HubConfig;
    use crate::services::fake_gh_cli::FakeGhCli;
    use crate::services::gh_cli::GhOutcome;
    use crate::services::memory_credential_store::MemoryCredentialStore;

    #[tokio::test]
    async fn discovery_uses_the_cached_enabled_catalog_and_profile_filter() {
        let config = HubConfig::from_map(&HashMap::from([
            ("LLM_HUB_PROFILES".into(), "one,two,off".into()),
            ("LLM_HUB_ONE_BASE_URL".into(), "http://127.0.0.1:9".into()),
            ("LLM_HUB_TWO_BASE_URL".into(), "http://127.0.0.1:9".into()),
            ("LLM_HUB_OFF_BASE_URL".into(), "http://127.0.0.1:9".into()),
            ("LLM_HUB_OFF_ENABLED".into(), "false".into()),
            ("LLM_HUB_OPENCODE_WINDOW_CAP".into(), "200000".into()),
        ]))
        .unwrap();
        let state = AppState::with_seams(
            config,
            None,
            Arc::new(MemoryCredentialStore::default()),
            Arc::new(FakeGhCli::new(GhOutcome::NotInstalled)),
        )
        .unwrap();
        state.set_model_cache(serde_json::json!({"data": [
            {"id": "one/m", "owned_by": "one", "context_window": 1_000_000},
            {"id": "two/m", "owned_by": "two"},
            {"id": "off/m", "owned_by": "off"},
        ]}));
        let query = ProfilesQuery {
            profiles: Some("one,off".into()),
            include_excluded: None,
        };

        let Json(catalog) = super::catalog(State(state), Query(query), HeaderMap::new()).await;
        let models = catalog["llm-hub"]["models"].as_object().unwrap();

        assert_eq!(models.len(), 1);
        assert_eq!(models["one/m"]["limit"]["input"], 200_000);
    }

    #[tokio::test]
    async fn a_window_cap_in_the_path_overrides_the_hub_setting() {
        let config = HubConfig::from_map(&HashMap::from([
            ("LLM_HUB_PROFILES".into(), "one".into()),
            ("LLM_HUB_ONE_BASE_URL".into(), "http://127.0.0.1:9".into()),
        ]))
        .unwrap();
        let state = AppState::with_seams(
            config,
            None,
            Arc::new(MemoryCredentialStore::default()),
            Arc::new(FakeGhCli::new(GhOutcome::NotInstalled)),
        )
        .unwrap();
        state.set_model_cache(serde_json::json!({"data": [
            {"id": "one/m", "owned_by": "one", "context_window": 1_000_000},
        ]}));

        let Json(uncapped) = super::catalog(
            State(state.clone()),
            Query(ProfilesQuery::default()),
            HeaderMap::new(),
        )
        .await;
        let Json(capped) = super::catalog_with_window_cap(
            State(state),
            Path(NonZeroU64::new(150_000).unwrap()),
            Query(ProfilesQuery::default()),
            HeaderMap::new(),
        )
        .await;

        assert!(
            uncapped["llm-hub"]["models"]["one/m"]["limit"]
                .get("input")
                .is_none()
        );
        assert_eq!(
            capped["llm-hub"]["models"]["one/m"]["limit"]["input"],
            150_000
        );
        assert_eq!(
            capped["llm-hub"]["models"]["one/m"]["limit"]["context"],
            1_000_000
        );
    }

    #[test]
    fn the_base_url_follows_the_address_the_client_used() {
        let mut headers = HeaderMap::new();
        assert_eq!(base_url(&headers, 8888), "http://localhost:8888/v1");

        headers.insert("host", "hub.local:9000".parse().unwrap());
        assert_eq!(base_url(&headers, 8888), "http://hub.local:9000/v1");

        headers.insert("x-forwarded-proto", "https".parse().unwrap());
        assert_eq!(base_url(&headers, 8888), "https://hub.local:9000/v1");
    }
}
