use axum::Json;
use axum::extract::{Query, State};
use serde::Deserialize;
use utoipa::IntoParams;

use crate::dependencies::state::AppState;
use crate::routes::admin::since_for_range;
use crate::schemas::app_error::AppError;
use crate::schemas::compaction_stats::CompactionStats;
use crate::schemas::error_body::ErrorBody;
use crate::services::compaction_stats;
use crate::services::store::now_ms;

const DEFAULT_RANGE: &str = "7d";
const VALID_RANGES: [&str; 3] = ["1d", "7d", "30d"];

#[derive(Debug, Deserialize, Default, IntoParams)]
#[into_params(parameter_in = Query)]
pub struct CompactionsQuery {
    /// `1d`, `7d` (default), or `30d`.
    #[serde(default)]
    pub range: Option<String>,
}

#[utoipa::path(get, operation_id = "compaction_analysis", path = "/api/compactions", tag = "stats", summary = "Compaction analysis", params(CompactionsQuery), responses((status = 200, description = "Compactions in the range", body = CompactionStats), (status = 400, description = "Invalid range.", body = ErrorBody), (status = 401, description = "Missing or invalid hub key.", body = ErrorBody), (status = 500, description = "Internal error.", body = ErrorBody)))]
pub async fn list(
    State(state): State<AppState>,
    Query(query): Query<CompactionsQuery>,
) -> Result<Json<CompactionStats>, AppError> {
    let range = query.range.unwrap_or_else(|| DEFAULT_RANGE.to_owned());
    if !VALID_RANGES.contains(&range.as_str()) {
        return Err(AppError::BadRequest(format!(
            "invalid range '{range}'; expected 1d, 7d, or 30d"
        )));
    }
    let since_ms = since_for_range(&range, now_ms())?
        .ok_or_else(|| AppError::BadRequest(format!("invalid compaction range '{range}'")))?;
    let report = tokio::task::spawn_blocking(move || {
        let Some(store) = state.store() else {
            return Err("compaction stats need a store".to_owned());
        };
        let limits = state.model_limits();
        compaction_stats::list(store, &range, since_ms, |profile, model| {
            let profile_limits = limits.for_profile(profile);
            profile_limits
                .get(model)
                .or_else(|| {
                    model
                        .rsplit_once('/')
                        .and_then(|(_, bare)| profile_limits.get(bare))
                })
                .map(|entry| entry.limit)
        })
    })
    .await
    .map_err(|error| AppError::Internal(format!("compaction read task failed: {error}")))?
    .map_err(AppError::Internal)?;
    Ok(Json(report))
}
