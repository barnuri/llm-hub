//! The `/api/local/*` routes of the Local Models page.

use std::path::PathBuf;

use axum::Json;
use axum::extract::{Path, Query, State};
use axum::http::StatusCode;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use utoipa::{IntoParams, ToSchema};

use crate::configs::{HubConfig, ManagedCommand};
use crate::consts::DEFAULT_LOCAL_HF_CACHE;
use crate::dependencies::state::AppState;
use crate::schemas::app_error::AppError;
use crate::schemas::error_body::ErrorBody;
use crate::services::local_models::hardware::{Hardware, free_disk_bytes};
use crate::services::local_models::hf::{HfFile, HfRepo, is_safe_repo};
use crate::services::local_models::jobs::{JobError, JobView};
use crate::services::local_models::{DownloadRequest, hf_error};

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

/// The query of a repository search.
#[derive(Debug, Deserialize, IntoParams)]
pub struct SearchQuery {
    q: String,
    /// `gguf` (default) or `mlx`.
    format: Option<String>,
}

/// The repositories of a search.
#[derive(Debug, Serialize, ToSchema)]
pub struct SearchReport {
    repos: Vec<HfRepo>,
}

/// The query of a file listing.
#[derive(Debug, Deserialize, IntoParams)]
pub struct FilesQuery {
    repo: String,
}

/// The GGUF models of a repository at one commit.
#[derive(Debug, Serialize, ToSchema)]
pub struct FilesReport {
    commit: String,
    files: Vec<HfFile>,
}

/// The Hugging Face token of the page.
#[derive(Deserialize, ToSchema)]
pub struct TokenInput {
    token: String,
}

/// The download jobs.
#[derive(Debug, Serialize, ToSchema)]
pub struct DownloadsReport {
    jobs: Vec<JobView>,
}

/// One download job.
#[derive(Debug, Serialize, ToSchema)]
pub struct DownloadReport {
    job: JobView,
}

#[utoipa::path(get, path = "/api/local/hf/search", tag = "models", summary = "Search Hugging Face repositories", params(SearchQuery), responses((status = 200, description = "Repositories by downloads", body = SearchReport), (status = 400, description = "Invalid request.", body = ErrorBody), (status = 502, description = "Hugging Face failed.", body = ErrorBody), (status = 401, description = "Missing or invalid hub key.", body = ErrorBody)))]
pub async fn hf_search(
    State(state): State<AppState>,
    Query(query): Query<SearchQuery>,
) -> Result<Json<SearchReport>, AppError> {
    let term = query.q.trim();
    let format = query.format.as_deref().unwrap_or("gguf");
    if term.is_empty() || !matches!(format, "gguf" | "mlx") {
        return Err(AppError::BadRequest(
            "q must not be empty and format is gguf or mlx".into(),
        ));
    }
    let service = state.local_models();
    let token = service.token().await;
    let repos = service
        .hf()
        .search(term, format, token.as_deref())
        .await
        .map_err(hf_error)?;
    Ok(Json(SearchReport { repos }))
}

#[utoipa::path(get, path = "/api/local/hf/files", tag = "models", summary = "List the GGUF models of a repository", params(FilesQuery), responses((status = 200, description = "Models, a split one as one entry", body = FilesReport), (status = 400, description = "Invalid request.", body = ErrorBody), (status = 403, description = "The repository needs a token.", body = ErrorBody), (status = 404, description = "Not found.", body = ErrorBody), (status = 502, description = "Hugging Face failed.", body = ErrorBody), (status = 401, description = "Missing or invalid hub key.", body = ErrorBody)))]
pub async fn hf_files(
    State(state): State<AppState>,
    Query(query): Query<FilesQuery>,
) -> Result<Json<FilesReport>, AppError> {
    if !is_safe_repo(&query.repo) {
        return Err(AppError::BadRequest("invalid repo".into()));
    }
    let service = state.local_models();
    let token = service.token().await;
    let snapshot = service
        .hf()
        .snapshot(&query.repo, token.as_deref())
        .await
        .map_err(hf_error)?;
    let files = snapshot
        .models()
        .into_iter()
        .map(|(file, _)| file)
        .collect();
    Ok(Json(FilesReport {
        commit: snapshot.commit,
        files,
    }))
}

fn writable(state: &AppState) -> Result<(), AppError> {
    if state.config().config_readonly {
        return Err(AppError::ReadOnly);
    }
    Ok(())
}

#[utoipa::path(put, path = "/api/local/hf/token", tag = "models", summary = "Keep a Hugging Face token in memory", request_body(content = TokenInput, description = "The token; empty clears it", content_type = "application/json"), responses((status = 204, description = "Kept until the hub restarts"), (status = 400, description = "Invalid request.", body = ErrorBody), (status = 403, description = "Config is read-only (LLM_HUB_CONFIG_READONLY=true).", body = ErrorBody), (status = 401, description = "Missing or invalid hub key.", body = ErrorBody)))]
pub async fn set_hf_token(
    State(state): State<AppState>,
    Json(input): Json<TokenInput>,
) -> Result<StatusCode, AppError> {
    writable(&state)?;
    state.local_models().set_token(&input.token)?;
    Ok(StatusCode::NO_CONTENT)
}

#[utoipa::path(get, path = "/api/local/downloads", tag = "models", summary = "List model downloads", responses((status = 200, description = "Jobs in start order", body = DownloadsReport), (status = 401, description = "Missing or invalid hub key.", body = ErrorBody)))]
pub async fn list_downloads(State(state): State<AppState>) -> Json<DownloadsReport> {
    Json(DownloadsReport {
        jobs: state.local_models().jobs().list(),
    })
}

#[utoipa::path(post, path = "/api/local/downloads", tag = "models", summary = "Download a model", request_body(content = DownloadRequest, description = "A GGUF model of a repository", content_type = "application/json"), responses((status = 202, description = "Started", body = DownloadReport), (status = 400, description = "Invalid request.", body = ErrorBody), (status = 403, description = "Config is read-only, or the repository needs a token.", body = ErrorBody), (status = 404, description = "Not found.", body = ErrorBody), (status = 409, description = "The id or a file is taken.", body = ErrorBody), (status = 502, description = "Hugging Face failed.", body = ErrorBody), (status = 507, description = "Too little disk space.", body = ErrorBody), (status = 401, description = "Missing or invalid hub key.", body = ErrorBody)))]
pub async fn start_download(
    State(state): State<AppState>,
    Json(request): Json<DownloadRequest>,
) -> Result<(StatusCode, Json<DownloadReport>), AppError> {
    writable(&state)?;
    if request.format != "gguf" {
        return Err(AppError::BadRequest("format must be gguf".into()));
    }
    let config = state.config();
    let (profile, local) = request
        .profile
        .as_deref()
        .and_then(|name| {
            let profile = config.profile(name)?;
            Some((&profile.name, profile.local.as_ref()?))
        })
        .ok_or_else(|| AppError::BadRequest("profile must name a KIND=local profile".into()))?;
    let pool = std::sync::Arc::clone(state.local_pool());
    let job = state
        .local_models()
        .start_gguf(request, profile, local, pool)
        .await?;
    Ok((StatusCode::ACCEPTED, Json(DownloadReport { job })))
}

fn job_error(error: &JobError) -> AppError {
    AppError::Rejected(error.status(), error.to_string())
}

#[utoipa::path(post, path = "/api/local/downloads/{id}/pause", tag = "models", summary = "Pause a download", params(("id" = String, Path, description = "Model id")), responses((status = 200, description = "Paused", body = DownloadReport), (status = 403, description = "Config is read-only (LLM_HUB_CONFIG_READONLY=true).", body = ErrorBody), (status = 404, description = "Not found.", body = ErrorBody), (status = 409, description = "The job is not running.", body = ErrorBody), (status = 401, description = "Missing or invalid hub key.", body = ErrorBody)))]
pub async fn pause_download(
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> Result<Json<DownloadReport>, AppError> {
    writable(&state)?;
    let jobs = state.local_models().jobs();
    let job = jobs.pause(&id).await.map_err(|error| job_error(&error))?;
    Ok(Json(DownloadReport { job }))
}

#[utoipa::path(post, path = "/api/local/downloads/{id}/resume", tag = "models", summary = "Resume a download", params(("id" = String, Path, description = "Model id")), responses((status = 200, description = "Running", body = DownloadReport), (status = 403, description = "Config is read-only (LLM_HUB_CONFIG_READONLY=true).", body = ErrorBody), (status = 404, description = "Not found.", body = ErrorBody), (status = 409, description = "The job is not paused or failed.", body = ErrorBody), (status = 507, description = "Too little disk space.", body = ErrorBody), (status = 401, description = "Missing or invalid hub key.", body = ErrorBody)))]
pub async fn resume_download(
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> Result<Json<DownloadReport>, AppError> {
    writable(&state)?;
    let jobs = state.local_models().jobs();
    let job = jobs.resume(&id).await.map_err(|error| job_error(&error))?;
    Ok(Json(DownloadReport { job }))
}

#[utoipa::path(delete, path = "/api/local/downloads/{id}", tag = "models", summary = "Cancel a download", params(("id" = String, Path, description = "Model id")), responses((status = 204, description = "Dropped; unfinished downloads lose their files"), (status = 403, description = "Config is read-only (LLM_HUB_CONFIG_READONLY=true).", body = ErrorBody), (status = 404, description = "Not found.", body = ErrorBody), (status = 500, description = "A partial file could not be removed.", body = ErrorBody), (status = 401, description = "Missing or invalid hub key.", body = ErrorBody)))]
pub async fn cancel_download(
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> Result<StatusCode, AppError> {
    writable(&state)?;
    let jobs = state.local_models().jobs();
    jobs.cancel(&id).await.map_err(|error| job_error(&error))?;
    Ok(StatusCode::NO_CONTENT)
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

    mod downloads {
        use axum::Router;
        use axum::body::Body;
        use axum::http::{Method, Request};
        use axum::routing::{delete, get, post, put};
        use tower::ServiceExt;
        use wiremock::matchers::{method, path, query_param};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        use super::*;
        use crate::hub_runtime::HubRuntime;
        use crate::services::local_models::manifest;

        const COMMIT: &str = "c0ffee";

        struct Fixture {
            dir: tempfile::TempDir,
            _server: MockServer,
            state: AppState,
            app: Router,
        }

        impl Fixture {
            async fn new(vars: &[(&str, &str)]) -> Self {
                let dir = tempfile::tempdir().unwrap();
                let server = MockServer::start().await;
                Mock::given(path("/api/models"))
                    .respond_with(
                        ResponseTemplate::new(200).set_body_json(json!([{ "id": "o/r" }])),
                    )
                    .mount(&server)
                    .await;
                Mock::given(method("GET"))
                    .and(path("/api/models/o/r"))
                    .and(query_param("blobs", "true"))
                    .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                        "sha": COMMIT,
                        "siblings": [
                            { "rfilename": "m-Q4_0.gguf", "size": 4 },
                            { "rfilename": "huge.gguf", "size": 1_u64 << 51 }
                        ]
                    })))
                    .mount(&server)
                    .await;
                Mock::given(path(format!("/o/r/resolve/{COMMIT}/m-Q4_0.gguf")))
                    .respond_with(ResponseTemplate::new(200).set_body_string("gguf"))
                    .mount(&server)
                    .await;
                let at = |name: &str| dir.path().join(name).display().to_string();
                let mut all = vec![
                    ("LLM_HUB_PROFILES".to_owned(), "mac".to_owned()),
                    ("LLM_HUB_MAC_KIND".to_owned(), "local".to_owned()),
                    ("LLM_HUB_MAC_REGISTRY".to_owned(), at("models.registry")),
                    ("LLM_HUB_MAC_HF_CACHE".to_owned(), at("hf")),
                    ("LLM_HUB_MAC_MODELS_DIR".to_owned(), at("models")),
                ];
                all.extend(
                    vars.iter()
                        .map(|(key, value)| ((*key).to_owned(), (*value).to_owned())),
                );
                let state = AppState::with_runtime(
                    HubConfig::from_map(&all.into_iter().collect()).unwrap(),
                    None,
                    Arc::new(MemoryCredentialStore::default()),
                    Arc::new(FakeGhCli::new(GhOutcome::NotInstalled)),
                    HubRuntime::in_dir(
                        dir.path(),
                        HashMap::from([("HF_ENDPOINT".to_owned(), server.uri())]),
                    ),
                )
                .unwrap();
                let app = Router::new()
                    .route("/search", get(hf_search))
                    .route("/files", get(hf_files))
                    .route("/token", put(set_hf_token))
                    .route("/d", get(list_downloads).post(start_download))
                    .route("/d/{id}/pause", post(pause_download))
                    .route("/d/{id}/resume", post(resume_download))
                    .route("/d/{id}", delete(cancel_download))
                    .with_state(state.clone());
                Self {
                    dir,
                    _server: server,
                    state,
                    app,
                }
            }

            async fn call(&self, method: Method, uri: &str, body: Value) -> (StatusCode, Value) {
                let request = Request::builder()
                    .method(method)
                    .uri(uri)
                    .header("content-type", "application/json")
                    .body(Body::from(body.to_string()))
                    .unwrap();
                let response = self.app.clone().oneshot(request).await.unwrap();
                let status = response.status();
                let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
                    .await
                    .unwrap();
                (
                    status,
                    serde_json::from_slice(&bytes).unwrap_or(Value::Null),
                )
            }

            async fn start(&self, file: &str, id: &str) -> (StatusCode, Value) {
                let body = json!({
                    "format": "gguf", "profile": "mac", "repo": "o/r", "file": file, "id": id
                });
                self.call(Method::POST, "/d", body).await
            }

            async fn finished(&self) -> Value {
                loop {
                    let (_, body) = self.call(Method::GET, "/d", Value::Null).await;
                    if body["jobs"][0]["state"] != "running" {
                        return body["jobs"][0].clone();
                    }
                    tokio::task::yield_now().await;
                }
            }

            fn registry(&self) -> String {
                std::fs::read_to_string(self.dir.path().join("models.registry")).unwrap()
            }

            fn snapshots(&self) -> PathBuf {
                self.dir.path().join("hf/models--o--r/snapshots")
            }
        }

        #[tokio::test]
        async fn a_download_adds_the_row_the_manifest_entry_and_the_pool_model() {
            let fx = Fixture::new(&[]).await;
            let (status, body) = fx.start("m-Q4_0.gguf", "m").await;
            assert_eq!(status, StatusCode::ACCEPTED, "{body}");
            assert_eq!(body["job"]["id"], "m");
            assert_eq!(fx.finished().await["state"], "done");
            assert_eq!(fx.registry(), "m|o/r|m-Q4_0.gguf|0.0|8192|Q4_0|\n");
            let saved = manifest::load(&fx.dir.path().join("hf")).unwrap();
            assert_eq!(
                saved.models[0].files,
                [format!("models--o--r/snapshots/{COMMIT}/m-Q4_0.gguf")]
            );
            assert_eq!(fx.state.local_pool().rows("mac").unwrap()[0].id, "m");
            assert_eq!(fx.start("m-Q4_0.gguf", "m").await.0, StatusCode::CONFLICT);
            for (uri, expected) in [
                ("/d/m/pause", 409),
                ("/d/m/resume", 409),
                ("/d/x/pause", 404),
            ] {
                let (status, body) = fx.call(Method::POST, uri, Value::Null).await;
                assert_eq!(status.as_u16(), expected);
                assert!(body["error"]["message"].is_string());
            }
            let (status, _) = fx.call(Method::DELETE, "/d/m", Value::Null).await;
            assert_eq!(status, StatusCode::NO_CONTENT);
        }

        #[tokio::test]
        async fn an_older_snapshot_is_reused_when_identical_and_refused_when_not() {
            let fx = Fixture::new(&[]).await;
            let older = fx.snapshots().join("a1");
            std::fs::create_dir_all(&older).unwrap();
            std::fs::write(older.join("m-Q4_0.gguf"), "other content").unwrap();
            assert_eq!(fx.start("m-Q4_0.gguf", "m").await.0, StatusCode::CONFLICT);
            std::fs::write(older.join("m-Q4_0.gguf"), "gguf").unwrap();
            assert_eq!(fx.start("m-Q4_0.gguf", "m").await.0, StatusCode::ACCEPTED);
            assert_eq!(fx.finished().await["state"], "done");
            assert!(!fx.snapshots().join(COMMIT).exists());
            let saved = manifest::load(&fx.dir.path().join("hf")).unwrap();
            assert!(saved.models[0].files.is_empty());
        }

        #[tokio::test]
        async fn bad_requests_name_their_status() {
            let fx = Fixture::new(&[]).await;
            for (file, id, expected) in [
                ("m-Q4_0.gguf", "a|b", 400),
                ("m-Q4_0.gguf", "a/b", 400),
                ("../m.gguf", "m", 400),
                ("/m.gguf", "m", 400),
                ("none.gguf", "m", 404),
                ("huge.gguf", "m", 507),
            ] {
                assert_eq!(fx.start(file, id).await.0.as_u16(), expected, "{file} {id}");
            }
            let models = fx.dir.path().join("models");
            std::fs::create_dir_all(&models).unwrap();
            std::fs::write(models.join("m.gguf"), "x").unwrap();
            assert_eq!(fx.start("m-Q4_0.gguf", "m").await.0, StatusCode::CONFLICT);
            for body in [
                json!({ "format": "ollama" }),
                json!({ "format": "gguf", "profile": "none" }),
                json!({ "format": "gguf", "profile": "mac", "repo": "a\nb" }),
            ] {
                let (status, _) = fx.call(Method::POST, "/d", body).await;
                assert_eq!(status, StatusCode::BAD_REQUEST);
            }
        }

        #[tokio::test]
        async fn search_files_and_token_answer_the_page() {
            let fx = Fixture::new(&[]).await;
            let (status, _) = fx
                .call(Method::PUT, "/token", json!({ "token": "tok" }))
                .await;
            assert_eq!(status, StatusCode::NO_CONTENT);
            let (_, body) = fx.call(Method::GET, "/search?q=r", Value::Null).await;
            assert_eq!(body["repos"][0]["repo"], "o/r");
            let (_, body) = fx.call(Method::GET, "/files?repo=o/r", Value::Null).await;
            assert_eq!(body["commit"], COMMIT);
            assert_eq!(body["files"][1]["name"], "m-Q4_0.gguf");
            assert_eq!(body["files"][1]["shards"], 1);
            assert!(!body.to_string().contains("tok\""));
            for (uri, expected) in [
                ("/search?q=%20", 400),
                ("/search?q=a&format=x", 400),
                ("/files?repo=..", 400),
                ("/files?repo=o/none", 404),
            ] {
                let (status, _) = fx.call(Method::GET, uri, Value::Null).await;
                assert_eq!(status.as_u16(), expected, "{uri}");
            }
        }

        #[tokio::test]
        async fn a_read_only_hub_refuses_every_write() {
            let fx = Fixture::new(&[("LLM_HUB_CONFIG_READONLY", "true")]).await;
            assert_eq!(fx.start("m-Q4_0.gguf", "m").await.0, StatusCode::FORBIDDEN);
            for (method, uri) in [
                (Method::POST, "/d/m/pause"),
                (Method::POST, "/d/m/resume"),
                (Method::DELETE, "/d/m"),
            ] {
                let (status, _) = fx.call(method, uri, Value::Null).await;
                assert_eq!(status, StatusCode::FORBIDDEN);
            }
            let (status, _) = fx
                .call(Method::PUT, "/token", json!({ "token": "t" }))
                .await;
            assert_eq!(status, StatusCode::FORBIDDEN);
        }
    }
}
