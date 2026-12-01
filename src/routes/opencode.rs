use axum::Json;
use axum::extract::{Query, State};
use axum::http::HeaderMap;
use serde_json::Value;

use crate::dependencies::state::AppState;
use crate::routes::models::{ProfilesQuery, enabled_models};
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
    let mut payload = enabled_models(&state).await;
    ProfileFilter::from_request(query.profiles.as_deref(), &headers).retain_models(&mut payload);
    Json(opencode_catalog::render(
        &payload,
        &state.config().opencode_context_caps,
    ))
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
        };

        let Json(catalog) = super::catalog(State(state), Query(query), HeaderMap::new()).await;
        let models = catalog["llm-hub"]["models"].as_object().unwrap();

        assert_eq!(models.len(), 1);
        assert_eq!(models["one/m"]["limit"]["input"], 200_000);
    }
}
