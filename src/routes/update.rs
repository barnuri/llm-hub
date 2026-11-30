use axum::Json;
use axum::extract::State;
use serde::Deserialize;
use serde_json::{Value, json};
use utoipa::ToSchema;

use crate::consts::VERSION;
use crate::dependencies::state::AppState;
use crate::schemas::app_error::AppError;
use crate::schemas::error_body::ErrorBody;
use crate::services::{env_writer, update};

/// Request to enable or disable automatic updates.
#[derive(Debug, Deserialize, ToSchema)]
pub struct UpdateAutoInput {
    pub enabled: bool,
}

fn status_value(state: &AppState) -> Value {
    let config = state.config();
    let saved = state.update_status().snapshot();
    let source_install = crate::utils::exe::current_exe_resolved()
        .ok()
        .and_then(|path| crate::services::source_install::find_source_repo(&path))
        .is_some();
    let up_to_date = saved
        .latest_version
        .as_deref()
        .map(|latest| latest == VERSION.split_once('+').map_or(VERSION, |(base, _)| base));
    json!({
        "current_version": VERSION,
        "latest_version": saved.latest_version,
        "up_to_date": if source_install { None } else { up_to_date },
        "auto_update": config.auto_update,
        "auto_update_overridden_by_env": std::env::var_os("LLM_HUB_AUTO_UPDATE").is_some(),
        "readonly": config.config_readonly,
        "source_install": source_install,
        "checking": state.update_status().checking(),
        "last_check_ms": saved.last_check_ms,
        "last_result": saved.last_result,
    })
}

/// Returns the current update status.
#[utoipa::path(get, path = "/api/update", tag = "system", summary = "Get update status", responses((status = 200, description = "Current update status", body = Object), (status = 401, description = "Missing or invalid hub key.", body = ErrorBody)))]
pub async fn status(State(state): State<AppState>) -> Json<Value> {
    Json(status_value(&state))
}

/// Checks for an update without installing it.
#[utoipa::path(post, path = "/api/update/check", tag = "system", summary = "Check for an update", responses((status = 200, description = "Update status after the check", body = Object), (status = 401, description = "Missing or invalid hub key.", body = ErrorBody)))]
pub async fn check(State(state): State<AppState>) -> Json<Value> {
    update::check_now(&state, false).await;
    Json(status_value(&state))
}

/// Checks for and installs an available update.
#[utoipa::path(post, path = "/api/update/install", tag = "system", summary = "Install an available update", responses((status = 200, description = "Update status after the install attempt", body = Object), (status = 403, description = "Config is read-only (LLM_HUB_CONFIG_READONLY=true).", body = ErrorBody), (status = 401, description = "Missing or invalid hub key.", body = ErrorBody)))]
pub async fn install(State(state): State<AppState>) -> Result<Json<Value>, AppError> {
    if state.config().config_readonly {
        return Err(AppError::ReadOnly);
    }
    update::check_now(&state, true).await;
    Ok(Json(status_value(&state)))
}

/// Changes the auto-update setting and hot-reloads it.
#[utoipa::path(post, path = "/api/update/auto", tag = "system", summary = "Set automatic updates", request_body(content = UpdateAutoInput, description = "Auto-update switch", content_type = "application/json"), responses((status = 200, description = "Update status", body = Object), (status = 403, description = "Config is read-only (LLM_HUB_CONFIG_READONLY=true).", body = ErrorBody), (status = 401, description = "Missing or invalid hub key.", body = ErrorBody)))]
pub async fn set_auto(
    State(state): State<AppState>,
    Json(input): Json<UpdateAutoInput>,
) -> Result<Json<Value>, AppError> {
    set_auto_in(
        &state,
        &input,
        state.runtime().env_file(),
        crate::routes::admin::reload_config,
    )
}

fn set_auto_in(
    state: &AppState,
    input: &UpdateAutoInput,
    env_file: &std::path::Path,
    reload: impl Fn(&AppState) -> Result<(), AppError>,
) -> Result<Json<Value>, AppError> {
    if state.config().config_readonly {
        return Err(AppError::ReadOnly);
    }
    env_writer::set_auto_update(env_file, input.enabled).map_err(AppError::Internal)?;
    reload(state)?;
    Ok(Json(status_value(state)))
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

    fn state(readonly: bool) -> AppState {
        let vars = HashMap::from([
            ("LLM_HUB_PROFILES".into(), "copilot".into()),
            (
                "LLM_HUB_COPILOT_BASE_URL".into(),
                "http://127.0.0.1:9".into(),
            ),
            ("LLM_HUB_CONFIG_READONLY".into(), readonly.to_string()),
        ]);
        AppState::with_seams(
            HubConfig::from_map(&vars).unwrap(),
            None,
            Arc::new(MemoryCredentialStore::default()),
            Arc::new(FakeGhCli::new(GhOutcome::NotInstalled)),
        )
        .unwrap()
    }

    #[test]
    fn status_has_the_public_contract() {
        let body = status_value(&state(false));

        assert_eq!(body["current_version"], VERSION);
        assert_eq!(body["auto_update"], true);
        assert_eq!(body["readonly"], false);
        assert_eq!(body["checking"], false);
    }

    #[tokio::test]
    async fn readonly_refuses_auto_update_and_install() {
        let state = state(true);
        let env = tempfile::tempdir().unwrap().path().join(".env");

        let auto = set_auto_in(
            &state,
            &UpdateAutoInput { enabled: false },
            &env,
            |_| Ok(()),
        );
        let install = install(State(state)).await;

        assert!(matches!(auto, Err(AppError::ReadOnly)));
        assert!(matches!(install, Err(AppError::ReadOnly)));
    }

    #[test]
    fn auto_update_writes_env_and_reloads() {
        let state = state(false);
        let dir = tempfile::tempdir().unwrap();
        let env = dir.path().join(".env");
        let reloaded = std::cell::Cell::new(false);

        let body = set_auto_in(&state, &UpdateAutoInput { enabled: false }, &env, |_| {
            reloaded.set(true);
            Ok(())
        })
        .unwrap()
        .0;

        assert!(reloaded.get());
        assert_eq!(
            std::fs::read_to_string(env).unwrap(),
            "LLM_HUB_AUTO_UPDATE=false\n"
        );
        assert_eq!(body["auto_update"], true);
    }

    #[test]
    fn a_running_check_is_visible() {
        let state = state(false);
        assert!(state.update_status().try_begin());

        let body = status_value(&state);

        assert_eq!(body["checking"], true);
        state.update_status().finish();
    }
}
