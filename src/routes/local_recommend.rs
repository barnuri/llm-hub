use axum::Json;
use axum::extract::Query;
use serde::Deserialize;
use serde_json::{Value, json};
use utoipa::IntoParams;

use crate::services::local_recommend::machine::Machine;
use crate::services::local_recommend::{Bandwidth, LocalRecommend};

use crate::schemas::error_body::ErrorBody;

const DEFAULT_LIMIT: usize = 10;
const MAX_LIMIT: usize = 100;

#[derive(Debug, Deserialize, IntoParams)]
pub struct RecommendQuery {
    /// RAM in GB. Detected when omitted.
    ram_gb: Option<f64>,
    /// GPU memory in GB. Detected when omitted.
    vram_gb: Option<f64>,
    /// Free disk in GB. No limit when omitted.
    disk_gb: Option<f64>,
    /// Logical CPUs. Detected when omitted.
    cpus: Option<usize>,
    /// Maximum rows per list, default 10, at most 100.
    limit: Option<usize>,
}

#[utoipa::path(get, path = "/api/local/recommend", tag = "models", summary = "Rank local models that fit a machine", params(RecommendQuery), responses((status = 200, description = "The machine and the ranked models", body = Object), (status = 400, description = "Invalid machine values.", body = ErrorBody), (status = 401, description = "Missing or invalid hub key.", body = ErrorBody)))]
pub async fn recommend(
    Query(query): Query<RecommendQuery>,
) -> Result<Json<Value>, (axum::http::StatusCode, Json<Value>)> {
    let machine = Machine::detect(query.ram_gb, query.vram_gb, query.disk_gb, query.cpus).map_err(
        |message| {
            (
                axum::http::StatusCode::BAD_REQUEST,
                Json(json!({ "error": message })),
            )
        },
    )?;
    let limit = query.limit.unwrap_or(DEFAULT_LIMIT).min(MAX_LIMIT);
    let suggestions = LocalRecommend::suggest(&machine, Bandwidth::default(), limit, true);
    Ok(Json(json!({
        "machine": {
            "ram_gb": machine.ram_gb,
            "vram_gb": machine.vram_gb,
            "unified": machine.unified,
            "disk_gb": machine.disk_gb,
            "cpus": machine.cpus,
        },
        "coding_agent": suggestions.coding_agent,
        "coding_agent_note": suggestions.coding_agent_note,
        "models": suggestions.models,
    })))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn recommend_ranks_for_the_passed_machine() {
        let query = RecommendQuery {
            ram_gb: Some(32.0),
            vram_gb: Some(8.0),
            disk_gb: Some(70.0),
            cpus: Some(12),
            limit: Some(3),
        };
        let Json(body) = recommend(Query(query)).await.unwrap();
        assert_eq!(body["machine"]["cpus"], 12);
        assert!(body["models"].as_array().unwrap().len() <= 3);
        assert!(body["coding_agent"].as_array().unwrap().len() <= 3);
    }
}
