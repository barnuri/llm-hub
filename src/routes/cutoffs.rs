use axum::Json;
use axum::extract::{Path, State};
use axum::http::StatusCode;
use chrono::Utc;
use serde_json::json;

use crate::dependencies::state::AppState;
use crate::schemas::app_error::AppError;
use crate::schemas::cutoff::Cutoff;
use crate::schemas::cutoff_input::CutoffInput;

#[utoipa::path(
    post,
    path = "/api/cutoffs",
    tag = "system",
    summary = "Add a cutoff",
    operation_id = "add_cutoff",
    request_body = CutoffInput,
    security(()),
    responses(
        (status = 200, description = "Cutoff added.", body = Cutoff),
        (status = 400, description = "Invalid cutoff.", body = crate::schemas::error_body::ErrorBody),
    )
)]
pub async fn add(
    State(state): State<AppState>,
    Json(input): Json<CutoffInput>,
) -> Result<(StatusCode, Json<Cutoff>), AppError> {
    let at = parse_input_time(input.at.as_deref(), input.in_seconds)?;
    let cutoff = state
        .cutoffs()
        .add(&input.scope, at)
        .map_err(AppError::BadRequest)?;
    Ok((StatusCode::OK, Json(cutoff)))
}

#[utoipa::path(
    get,
    path = "/api/cutoffs",
    tag = "system",
    summary = "List cutoffs",
    operation_id = "list_cutoffs",
    security(()),
    responses((status = 200, description = "Active cutoffs.", body = [Cutoff]))
)]
pub async fn list(State(state): State<AppState>) -> Json<Vec<Cutoff>> {
    Json(state.cutoffs().list())
}

#[utoipa::path(
    delete,
    path = "/api/cutoffs/{id}",
    tag = "system",
    summary = "Remove a cutoff",
    operation_id = "remove_cutoff",
    params(("id" = String, Path)),
    security(()),
    responses(
        (status = 200, description = "Cutoff removed.", body = Object),
        (status = 404, description = "Cutoff not found.", body = crate::schemas::error_body::ErrorBody),
    )
)]
pub async fn remove(
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> Result<Json<serde_json::Value>, AppError> {
    if !state.cutoffs().remove(&id) {
        return Err(AppError::NotFound(format!("cutoff not found: {id}")));
    }
    Ok(Json(json!({"removed": id})))
}

fn parse_time(value: &str) -> Result<chrono::DateTime<Utc>, AppError> {
    crate::services::cutoff_time::parse(value).map_err(AppError::BadRequest)
}

fn parse_input_time(
    at: Option<&str>,
    in_seconds: Option<u64>,
) -> Result<chrono::DateTime<Utc>, AppError> {
    match (at, in_seconds) {
        (Some(at), None) => parse_time(at),
        (None, Some(seconds)) => Utc::now()
            .checked_add_signed(chrono::Duration::seconds(
                i64::try_from(seconds)
                    .map_err(|_| AppError::BadRequest("in_seconds is too large".into()))?,
            ))
            .ok_or_else(|| AppError::BadRequest("in_seconds is too large".into())),
        _ => Err(AppError::BadRequest(
            "provide exactly one of at or in_seconds".into(),
        )),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn relative_time_is_future() {
        let parsed = parse_time("+2m").unwrap();
        assert!(parsed > Utc::now());
    }

    #[test]
    fn absolute_time_normalizes_to_utc() {
        let parsed = parse_time("2026-01-01T00:00:00+02:00").unwrap();
        assert_eq!(parsed.to_rfc3339(), "2025-12-31T22:00:00+00:00");
    }

    #[test]
    fn input_accepts_in_seconds() {
        let parsed = parse_input_time(None, Some(60)).unwrap();
        assert!(parsed > Utc::now());
    }

    #[test]
    fn input_requires_exactly_one_time_form() {
        assert!(parse_input_time(None, None).is_err());
        assert!(parse_input_time(Some("+1m"), Some(60)).is_err());
    }

    #[test]
    fn invalid_time_is_bad_request() {
        assert!(parse_time("tomorrow").is_err());
        assert!(parse_time("+1d").is_err());
    }
}
