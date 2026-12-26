//! The `/api/local/*` routes of the Local Models page.

use std::path::PathBuf;

use axum::Json;
use axum::extract::State;
use axum::http::StatusCode;
use serde::Serialize;
use serde_json::{Value, json};
use utoipa::ToSchema;

use crate::configs::{HubConfig, ManagedCommand};
use crate::consts::DEFAULT_LOCAL_HF_CACHE;
use crate::dependencies::state::AppState;
use crate::schemas::error_body::ErrorBody;
use crate::services::local_models::hardware::{Hardware, free_disk_bytes};

const BYTES_PER_GB: f64 = 1_073_741_824.0;

/// The hardware of the hub's machine. Sizes are in GiB.
#[derive(Debug, Serialize, ToSchema)]
pub struct HardwareReport {
    ram_gb: f64,
    /// Discrete GPU memory, 0 when there is none or the memory is unified.
    vram_gb: f64,
    /// The GPU shares RAM (Apple silicon).
    unified: bool,
    cpus: usize,
    cpu_name: Option<String>,
    gpu_name: Option<String>,
    /// Free space of `disk_path`, `null` when unknown.
    disk_free_gb: Option<f64>,
    /// The Hugging Face cache of the first local profile, else the default cache.
    disk_path: String,
    /// MLX runs only on macOS on Apple silicon.
    mlx_supported: bool,
    /// Names of the `KIND=local` profiles.
    local_profiles: Vec<String>,
}

#[utoipa::path(get, path = "/api/local/hardware", tag = "models", summary = "Describe this machine for local models", responses((status = 200, description = "Memory, processor names, free disk and local profiles", body = HardwareReport), (status = 500, description = "The RAM size is not detectable.", body = ErrorBody), (status = 401, description = "Missing or invalid hub key.", body = ErrorBody)))]
pub async fn hardware(
    State(state): State<AppState>,
) -> Result<Json<HardwareReport>, (StatusCode, Json<Value>)> {
    let config = state.config();
    tokio::task::spawn_blocking(move || Hardware::cached().map(|found| report(found, &config)))
        .await
        .map_err(|error| error.to_string())
        .and_then(|result| result)
        .map(Json)
        .map_err(|message| {
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(json!({ "error": { "message": message, "type": "server_error" } })),
            )
        })
}

fn report(hardware: &Hardware, config: &HubConfig) -> HardwareReport {
    let locals: Vec<_> = config
        .profiles
        .iter()
        .filter_map(|profile| Some((&profile.name, profile.local.as_ref()?)))
        .collect();
    let disk_path = locals
        .first()
        .map_or_else(default_hf_cache, |(_, local)| local.hf_cache.clone());
    #[allow(
        clippy::cast_precision_loss,
        reason = "disk sizes are far below 2^53 bytes"
    )]
    let disk_free_gb = free_disk_bytes(&disk_path).map(|bytes| bytes as f64 / BYTES_PER_GB);
    let machine = hardware.machine;
    HardwareReport {
        ram_gb: machine.ram_gb,
        vram_gb: machine.vram_gb,
        unified: machine.unified,
        cpus: machine.cpus,
        cpu_name: hardware.cpu_name.clone(),
        gpu_name: hardware.gpu_name.clone(),
        disk_free_gb,
        disk_path: disk_path.display().to_string(),
        mlx_supported: cfg!(all(target_os = "macos", target_arch = "aarch64")),
        local_profiles: locals.iter().map(|(name, _)| (*name).clone()).collect(),
    }
}

fn default_hf_cache() -> PathBuf {
    let home = std::env::var("HOME")
        .or_else(|_| std::env::var("USERPROFILE"))
        .ok();
    PathBuf::from(ManagedCommand::expand_home(
        DEFAULT_LOCAL_HF_CACHE.into(),
        home.as_deref(),
    ))
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;

    use std::sync::Arc;

    use super::*;
    use crate::services::fake_gh_cli::FakeGhCli;
    use crate::services::gh_cli::GhOutcome;
    use crate::services::local_recommend::machine::Machine;
    use crate::services::memory_credential_store::MemoryCredentialStore;

    fn hardware_of_a_pc() -> Hardware {
        Hardware {
            machine: Machine {
                ram_gb: 32.0,
                vram_gb: 8.0,
                unified: false,
                disk_gb: None,
                cpus: 12,
            },
            cpu_name: Some("CPU".to_owned()),
            gpu_name: None,
        }
    }

    fn config(vars: &[(&str, &str)]) -> HubConfig {
        let vars: HashMap<String, String> = vars
            .iter()
            .map(|(key, value)| ((*key).to_owned(), (*value).to_owned()))
            .collect();
        HubConfig::from_map(&vars).unwrap()
    }

    #[test]
    fn report_takes_the_disk_and_names_of_the_local_profiles() {
        let dir = tempfile::tempdir().unwrap();
        let cache = dir.path().to_str().unwrap();
        let config = config(&[
            ("LLM_HUB_PROFILES", "mac"),
            ("LLM_HUB_MAC_KIND", "local"),
            ("LLM_HUB_MAC_REGISTRY", "registry"),
            ("LLM_HUB_MAC_HF_CACHE", cache),
        ]);
        let body = serde_json::to_value(report(&hardware_of_a_pc(), &config)).unwrap();
        assert_eq!(body["local_profiles"], json!(["mac"]));
        assert_eq!(body["disk_path"], cache);
        assert!(body["disk_free_gb"].as_f64().unwrap() > 0.0);
        assert_eq!(body["ram_gb"], 32.0);
        assert_eq!(body["cpu_name"], "CPU");
        assert_eq!(body["gpu_name"], Value::Null);
    }

    #[test]
    fn report_without_a_local_profile_uses_the_default_cache() {
        let config = config(&[
            ("LLM_HUB_PROFILES", "up"),
            ("LLM_HUB_UP_BASE_URL", "http://127.0.0.1:1/v1"),
            ("LLM_HUB_UP_API_KEY", "key"),
        ]);
        let report = report(&hardware_of_a_pc(), &config);
        assert!(report.local_profiles.is_empty());
        assert!(PathBuf::from(&report.disk_path).ends_with("huggingface/hub"));
    }

    #[tokio::test]
    async fn the_route_reports_this_machine() {
        let state = AppState::with_seams(
            config(&[
                ("LLM_HUB_PROFILES", "up"),
                ("LLM_HUB_UP_BASE_URL", "http://127.0.0.1:1/v1"),
                ("LLM_HUB_UP_API_KEY", "key"),
            ]),
            None,
            Arc::new(MemoryCredentialStore::default()),
            Arc::new(FakeGhCli::new(GhOutcome::NotInstalled)),
        )
        .unwrap();
        let Json(found) = hardware(State(state)).await.unwrap();
        assert!(found.ram_gb > 0.0);
        assert!(found.cpus > 0);
    }
}
