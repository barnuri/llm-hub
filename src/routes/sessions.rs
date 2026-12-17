use axum::Json;
use axum::extract::{Path, Query, State};
use serde::Deserialize;
use utoipa::IntoParams;

use crate::dependencies::state::AppState;
use crate::routes::admin::since_for_range;
use crate::schemas::app_error::AppError;
use crate::schemas::error_body::ErrorBody;
use crate::schemas::scope_kind::ScopeKind;
use crate::schemas::session_detail::SessionDetail;
use crate::schemas::session_list::SessionList;
use crate::services::pricing::PricingBook;
use crate::services::session_insights;
use crate::services::session_source;
use crate::services::store::{Store, now_ms};

const DEFAULT_SESSIONS_RANGE: &str = "7d";

#[derive(Debug, Deserialize, Default, IntoParams)]
#[into_params(parameter_in = Query)]
pub struct SessionsQuery {
    /// `today`, `1d`, `7d` (default), `30d`, or `all`.
    #[serde(default)]
    pub range: Option<String>,
}

#[utoipa::path(get, path = "/api/sessions", tag = "sessions", summary = "List sessions", params(SessionsQuery), responses((status = 200, description = "Sessions in the range", body = Object), (status = 500, description = "Internal error.", body = ErrorBody), (status = 401, description = "Missing or invalid hub key.", body = ErrorBody)))]
pub async fn list(
    State(state): State<AppState>,
    Query(query): Query<SessionsQuery>,
) -> Result<Json<SessionList>, AppError> {
    let range = query
        .range
        .unwrap_or_else(|| DEFAULT_SESSIONS_RANGE.to_owned());
    let since_ms = since_for_range(&range, now_ms())?;
    let list = read_sessions(state, move |store, book| {
        session_insights::list_sessions(store, &range, since_ms, book)
    })
    .await?;
    Ok(Json(list))
}

#[utoipa::path(get, path = "/api/sessions/{worker}", tag = "sessions", summary = "Session detail", params(("worker" = String, Path, description = "Worker key")), responses((status = 200, description = "One session", body = Object), (status = 404, description = "Not found.", body = ErrorBody), (status = 500, description = "Internal error.", body = ErrorBody), (status = 401, description = "Missing or invalid hub key.", body = ErrorBody)))]
pub async fn detail(
    State(state): State<AppState>,
    Path(worker): Path<String>,
    Query(query): Query<SessionsQuery>,
) -> Result<Json<SessionDetail>, AppError> {
    worker_detail(state, worker, query).await
}

#[utoipa::path(get, path = "/api/sessions/by-id/{session}", tag = "sessions", summary = "Session detail by raw session id", description = "The same detail as `GET /api/sessions/{worker}`, for the worker key the hub derives from the raw session id that the client sent (any source in the HTTP API doc's session sources, such as `x-llm-hub-session-id`, `x-session-id`, the `/s/{session}/v1/` path or body `prompt_cache_key`). An id outside `[A-Za-z0-9._-]{1,128}` is hashed the same way the proxy hashes it. `summary.cost_usd` is the session's cost.", params(("session" = String, Path, description = "Raw session id"), SessionsQuery), responses((status = 200, description = "One session", body = Object), (status = 404, description = "Not found.", body = ErrorBody), (status = 500, description = "Internal error.", body = ErrorBody), (status = 401, description = "Missing or invalid hub key.", body = ErrorBody)))]
pub async fn detail_by_id(
    State(state): State<AppState>,
    Path(session): Path<String>,
    Query(query): Query<SessionsQuery>,
) -> Result<Json<SessionDetail>, AppError> {
    let Some(session) = session_source::normalize(session.as_bytes()) else {
        return Err(AppError::NotFound("no such session".into()));
    };
    let worker = state.selection_log().scope_key(ScopeKind::Worker, &session);
    worker_detail(state, worker, query).await
}

async fn worker_detail(
    state: AppState,
    worker: String,
    query: SessionsQuery,
) -> Result<Json<SessionDetail>, AppError> {
    let range = query
        .range
        .unwrap_or_else(|| DEFAULT_SESSIONS_RANGE.to_owned());
    let since_ms = since_for_range(&range, now_ms())?;
    let wanted = worker.clone();
    let detail = read_sessions(state, move |store, book| {
        session_insights::session_detail(store, &wanted, since_ms, book)
    })
    .await?;
    detail.map(Json).ok_or_else(|| {
        AppError::NotFound(format!(
            "no requests for session '{worker}' in range '{range}'"
        ))
    })
}

/// Runs a session read on the blocking pool, because it scans the store under its connection lock.
async fn read_sessions<T, F>(state: AppState, read: F) -> Result<T, AppError>
where
    T: Send + 'static,
    F: FnOnce(&Store, &PricingBook) -> Result<T, String> + Send + 'static,
{
    tokio::task::spawn_blocking(move || {
        let store = sqlite_store(&state)?;
        let book = state.pricing_book();
        read(store, &book).map_err(AppError::Internal)
    })
    .await
    .map_err(|e| AppError::Internal(format!("session read task failed: {e}")))?
}

fn sqlite_store(state: &AppState) -> Result<&Store, AppError> {
    match state.store() {
        Some(store) if matches!(store, Store::Sqlite(_)) => Ok(store),
        _ => Err(AppError::BadRequest(
            "session insights need persistence on the sqlite store (LLM_HUB_PERSISTENT=true, LLM_HUB_STORE=sqlite)".into(),
        )),
    }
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

    fn state_with_store(store: Store) -> AppState {
        let vars: HashMap<String, String> = [
            ("LLM_HUB_PROFILES", "copilot"),
            ("LLM_HUB_COPILOT_BASE_URL", "http://127.0.0.1:9"),
        ]
        .into_iter()
        .map(|(key, value)| (key.to_string(), value.to_string()))
        .collect();
        AppState::with_seams(
            HubConfig::from_map(&vars).unwrap(),
            Some(store),
            Arc::new(MemoryCredentialStore::default()),
            Arc::new(FakeGhCli::new(GhOutcome::NotInstalled)),
        )
        .unwrap()
    }

    fn temp_sqlite_store(dir: &tempfile::TempDir) -> Store {
        let path = dir.path().join("sessions.db");
        Store::open("sqlite", Some(path.to_str().unwrap())).unwrap()
    }

    #[tokio::test]
    async fn unknown_range_bad_request() {
        let dir = tempfile::tempdir().unwrap();
        let state = state_with_store(temp_sqlite_store(&dir));
        let query = || SessionsQuery {
            range: Some("2y".into()),
        };
        let listed = list(State(state.clone()), Query(query())).await;
        let detailed = detail(State(state), Path("demo-worker".into()), Query(query())).await;
        assert!(matches!(listed, Err(AppError::BadRequest(_))));
        assert!(matches!(detailed, Err(AppError::BadRequest(_))));
    }

    #[tokio::test]
    async fn json_store_session_routes_bad_request() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("stats.json");
        let store = Store::open("json", Some(path.to_str().unwrap())).unwrap();
        let state = state_with_store(store);
        let listed = list(State(state.clone()), Query(SessionsQuery::default())).await;
        let detailed = detail(
            State(state),
            Path("demo-worker".into()),
            Query(SessionsQuery::default()),
        )
        .await;
        assert!(matches!(listed, Err(AppError::BadRequest(_))));
        assert!(matches!(detailed, Err(AppError::BadRequest(_))));
    }

    #[tokio::test]
    async fn unknown_worker_not_found() {
        let dir = tempfile::tempdir().unwrap();
        let state = state_with_store(temp_sqlite_store(&dir));
        let detailed = detail(
            State(state),
            Path("missing-worker".into()),
            Query(SessionsQuery::default()),
        )
        .await;
        assert!(matches!(detailed, Err(AppError::NotFound(_))));
    }

    #[tokio::test]
    async fn by_id_reads_the_worker_the_session_id_hashes_to() {
        let dir = tempfile::tempdir().unwrap();
        let state = state_with_store(temp_sqlite_store(&dir));
        let worker = state
            .selection_log()
            .scope_key(ScopeKind::Worker, "raw-session-1");
        let Some(Store::Sqlite(connection)) = state.store() else {
            panic!("expected sqlite store");
        };
        connection
            .lock()
            .unwrap()
            .execute(
                "INSERT INTO requests (ts_ms, model, profile, status, latency_ms, tokens_in, tokens_out, client, worker)
                 VALUES (?1, 'profile/model', 'profile', 200, 1, 100, 10, 'freehand', ?2)",
                rusqlite::params![i64::try_from(now_ms()).unwrap(), worker],
            )
            .unwrap();

        let found = detail_by_id(
            State(state.clone()),
            Path("raw-session-1".into()),
            Query(SessionsQuery::default()),
        )
        .await
        .unwrap();
        let missing = detail_by_id(
            State(state),
            Path("raw-session-2".into()),
            Query(SessionsQuery::default()),
        )
        .await;

        assert_eq!(found.0.summary.worker, worker);
        assert_eq!(found.0.summary.requests, 1);
        assert!(matches!(missing, Err(AppError::NotFound(_))));
    }

    #[tokio::test]
    async fn by_id_hashes_an_odd_id_like_the_proxy_and_404s_an_over_long_one() {
        let dir = tempfile::tempdir().unwrap();
        let state = state_with_store(temp_sqlite_store(&dir));
        let hashed = session_source::normalize(b"qwen-code:ses 1").unwrap();
        let worker = state.selection_log().scope_key(ScopeKind::Worker, &hashed);
        let Some(Store::Sqlite(connection)) = state.store() else {
            panic!("expected sqlite store");
        };
        connection
            .lock()
            .unwrap()
            .execute(
                "INSERT INTO requests (ts_ms, model, profile, status, latency_ms, tokens_in, tokens_out, client, worker)
                 VALUES (?1, 'profile/model', 'profile', 200, 1, 100, 10, 'qwen', ?2)",
                rusqlite::params![i64::try_from(now_ms()).unwrap(), worker],
            )
            .unwrap();

        let found = detail_by_id(
            State(state.clone()),
            Path("qwen-code:ses 1".into()),
            Query(SessionsQuery::default()),
        )
        .await
        .unwrap();
        let too_long = detail_by_id(
            State(state),
            Path("x".repeat(5000)),
            Query(SessionsQuery::default()),
        )
        .await;

        assert_eq!(found.0.summary.worker, worker);
        assert!(matches!(too_long, Err(AppError::NotFound(_))));
    }
}
