//! The Local Models page: what this machine can run, and the downloads of its models.

pub mod downloader;
pub mod hardware;
pub mod hf;
pub mod jobs;
pub mod manifest;

use std::collections::HashMap;
use std::fmt;
use std::path::{Component, Path, PathBuf};
use std::sync::{Arc, PoisonError, RwLock};

use serde::Deserialize;
use utoipa::ToSchema;

use self::downloader::{Downloader, FileSpec};
use self::hf::{Blob, HfClient, HfError, is_safe_path, is_safe_repo};
use self::jobs::{Completion, JobSpec, JobTable, JobView};
use self::manifest::ManifestEntry;
use crate::configs::LocalServingConfig;
use crate::schemas::app_error::AppError;
use crate::services::local_serving::pool::LocalPool;
use crate::services::local_serving::registry_rows;
use crate::services::local_tuner::registry::row_id;

/// The context size of a new registry row when the request gives none.
const DEFAULT_CTX: u64 = 8192;
const BYTES_PER_GB: f64 = 1_073_741_824.0;
const TOKEN_VARS: [&str; 5] = [
    "HF_TOKEN",
    "HF_TOKEN_PATH",
    "HF_HOME",
    "HOME",
    "USERPROFILE",
];

/// A download the page asks for.
#[derive(Debug, Clone, Deserialize, ToSchema)]
pub struct DownloadRequest {
    /// Only `gguf` for now.
    pub format: String,
    /// The `KIND=local` profile whose registry gets the model.
    pub profile: Option<String>,
    pub repo: Option<String>,
    /// The listed file name, the first shard of a split model.
    pub file: Option<String>,
    /// The model id of the new registry row.
    pub id: Option<String>,
    pub ctx: Option<u64>,
}

/// The download service of the Local Models page.
pub struct LocalModels {
    hf: HfClient,
    jobs: JobTable,
    /// The token the page sent. It lives only in memory.
    token: RwLock<Option<String>>,
    /// The variables that name a Hugging Face token.
    env: HashMap<String, String>,
}

impl fmt::Debug for LocalModels {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("LocalModels")
            .field("jobs", &self.jobs)
            .finish_non_exhaustive()
    }
}

impl LocalModels {
    /// # Errors
    /// Returns a message when an HTTP client cannot be built.
    pub fn new(vars: &HashMap<String, String>) -> Result<Self, String> {
        #[cfg(not(test))]
        let downloader = Downloader::new();
        // Tests must not depend on the free space of the test machine.
        #[cfg(test)]
        let downloader = Downloader::with_free_disk(|_| Some(1 << 50));
        let env = TOKEN_VARS
            .iter()
            .filter_map(|key| Some(((*key).to_owned(), vars.get(*key)?.clone())))
            .collect();
        Ok(Self {
            hf: HfClient::new(vars.get("HF_ENDPOINT").map(String::as_str))?,
            jobs: JobTable::new(downloader.map_err(|error| error.to_string())?),
            token: RwLock::default(),
            env,
        })
    }

    pub fn hf(&self) -> &HfClient {
        &self.hf
    }

    pub fn jobs(&self) -> &JobTable {
        &self.jobs
    }

    /// Keeps `token` in memory. An empty token clears it.
    ///
    /// # Errors
    /// Refuses a token with spaces or control characters.
    pub fn set_token(&self, token: &str) -> Result<(), AppError> {
        let token = token.trim();
        if !token.bytes().all(|b| b.is_ascii_graphic()) {
            return Err(AppError::BadRequest(
                "the token has invalid characters".into(),
            ));
        }
        let mut slot = self.token.write().unwrap_or_else(PoisonError::into_inner);
        *slot = (!token.is_empty()).then(|| token.to_owned());
        Ok(())
    }

    /// The token of the page, else `HF_TOKEN`, else the token file of `huggingface-cli`.
    pub async fn token(&self) -> Option<String> {
        let set = self
            .token
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .clone();
        let var = |key| {
            self.env
                .get(key)
                .map(|value| value.trim())
                .filter(|value| !value.is_empty())
        };
        if let Some(token) = set.or_else(|| var("HF_TOKEN").map(str::to_owned)) {
            return Some(token);
        }
        let path = var("HF_TOKEN_PATH")
            .map(PathBuf::from)
            .or_else(|| Some(Path::new(var("HF_HOME")?).join("token")))
            .or_else(|| {
                let home = var("HOME").or_else(|| var("USERPROFILE"))?;
                Some(
                    Path::new(home)
                        .join(".cache")
                        .join("huggingface")
                        .join("token"),
                )
            })?;
        let text = tokio::fs::read_to_string(path).await.ok()?;
        Some(text.trim().to_owned()).filter(|token| !token.is_empty())
    }

    /// Starts the download of a GGUF model into the cache of a local profile. After the last file
    /// the job adds the registry row, records the manifest and reloads the pool.
    ///
    /// # Errors
    /// 400 for a bad field, 404 for an unknown file, 409 for a used id or a conflicting file,
    /// 507 for too little disk and 502 when Hugging Face fails.
    pub async fn start_gguf(
        &self,
        request: DownloadRequest,
        profile: &str,
        local: &LocalServingConfig,
        pool: Arc<LocalPool>,
    ) -> Result<JobView, AppError> {
        let target = Target::new(request, profile, local)?;
        let target = blocking(move || target.unused_id().map(|()| target)).await?;
        let token = self.token().await;
        let snapshot = self
            .hf
            .snapshot(&target.repo, token.as_deref())
            .await
            .map_err(hf_error)?;
        let (file, blobs) = snapshot
            .models()
            .into_iter()
            .find(|(file, _)| file.name == target.file)
            .ok_or_else(|| AppError::NotFound("the repository has no such GGUF file".into()))?;
        let blobs: Vec<Blob> = blobs.into_iter().cloned().collect();
        let commit = snapshot.commit.clone();
        let (target, blobs, plan) = blocking(move || {
            let plan = target.plan(&commit, &blobs)?;
            Ok((target, blobs, plan))
        })
        .await?;
        let files = blobs
            .iter()
            .zip(&plan.dests)
            .map(|(blob, dest)| FileSpec {
                url: self
                    .hf
                    .resolve_url(&target.repo, &snapshot.commit, &blob.path),
                dest: dest.clone(),
                size: blob.size,
                sha256: blob.sha256.clone(),
            })
            .collect();
        #[allow(clippy::cast_precision_loss, reason = "model sizes are far below 2^53")]
        let size_gb = file.size_bytes.unwrap_or_default() as f64 / BYTES_PER_GB;
        let row = format!(
            "{}|{}|{}|{size_gb:.1}|{}|{}|",
            target.id,
            target.repo,
            target.file,
            target.ctx,
            file.quant.unwrap_or_default()
        );
        let entry = ManifestEntry {
            format: "gguf".into(),
            profile: target.profile,
            id: target.id.clone(),
            repo: target.repo,
            commit: snapshot.commit,
            files: plan.written,
            size_bytes: file.size_bytes,
        };
        let spec = JobSpec {
            id: target.id,
            format: "gguf".into(),
            files,
            token,
            on_complete: completion(target.registry, target.hf_cache, row, entry, pool),
        };
        self.jobs
            .start(spec)
            .await
            .map_err(|error| AppError::Rejected(error.status(), error.to_string()))
    }
}

/// Runs after the last file. A second run changes nothing.
fn completion(
    registry: PathBuf,
    hf_cache: PathBuf,
    row: String,
    entry: ManifestEntry,
    pool: Arc<LocalPool>,
) -> Completion {
    Arc::new(move || {
        registry_rows::append_row(&registry, &row)?;
        manifest::record(&hf_cache, entry.clone())?;
        pool.reload_now();
        Ok(())
    })
}

async fn blocking<T: Send + 'static>(
    work: impl FnOnce() -> Result<T, AppError> + Send + 'static,
) -> Result<T, AppError> {
    tokio::task::spawn_blocking(work)
        .await
        .map_err(|error| AppError::Internal(error.to_string()))?
}

/// The HTTP error of a failed Hugging Face call. A 401 would read as a bad hub key, so it is 403.
#[allow(
    clippy::needless_pass_by_value,
    reason = "`map_err` passes the error by value"
)]
pub fn hf_error(error: HfError) -> AppError {
    let message = error.to_string();
    match error {
        HfError::Status(status) if status.as_u16() == 401 || status.as_u16() == 403 => {
            AppError::Rejected(
                axum::http::StatusCode::FORBIDDEN,
                format!("{message}; the repository needs a Hugging Face token with access"),
            )
        }
        HfError::Status(axum::http::StatusCode::NOT_FOUND) => AppError::NotFound(message),
        _ => AppError::UpstreamUnavailable(message),
    }
}

/// The checked fields of a request and the paths of its profile.
struct Target {
    profile: String,
    repo: String,
    file: String,
    id: String,
    ctx: u64,
    registry: PathBuf,
    models_dir: PathBuf,
    hf_cache: PathBuf,
}

/// Where each file of a model goes.
struct Plan {
    dests: Vec<PathBuf>,
    /// The files that did not exist before, relative to the cache.
    written: Vec<String>,
}

impl Target {
    fn new(
        request: DownloadRequest,
        profile: &str,
        local: &LocalServingConfig,
    ) -> Result<Self, AppError> {
        let bad = |field: &str| AppError::BadRequest(format!("missing or invalid {field}"));
        let repo = request
            .repo
            .filter(|repo| is_safe_repo(repo))
            .ok_or_else(|| bad("repo"))?;
        let file = request
            .file
            .filter(|file| is_safe_path(file))
            .ok_or_else(|| bad("file"))?;
        // The id is a file name in the models folder and a registry column.
        let id = request
            .id
            .filter(|id| is_safe_path(id) && !id.contains('/'))
            .ok_or_else(|| bad("id"))?;
        Ok(Self {
            profile: profile.to_owned(),
            repo,
            file,
            id,
            ctx: request.ctx.filter(|ctx| *ctx > 0).unwrap_or(DEFAULT_CTX),
            registry: local.registry.clone(),
            models_dir: local.models_dir.clone(),
            hf_cache: local.hf_cache.clone(),
        })
    }

    /// Refuses an id of a registry row or of `<models_dir>/<id>.gguf`, which would win over the
    /// new download.
    fn unused_id(&self) -> Result<(), AppError> {
        let text = match std::fs::read_to_string(&self.registry) {
            Ok(text) => text,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => String::new(),
            Err(error) => {
                return Err(AppError::Internal(format!("cannot read registry: {error}")));
            }
        };
        if text.lines().any(|line| row_id(line) == Some(&self.id)) {
            return Err(AppError::Conflict(format!(
                "the registry already has the id {:?}",
                self.id
            )));
        }
        let linked = self.models_dir.join(format!("{}.gguf", self.id));
        if linked.exists() {
            return Err(AppError::Conflict(format!(
                "{} already exists",
                linked.display()
            )));
        }
        Ok(())
    }

    /// Puts the files into `snapshots/<commit>`. The pool picks the first snapshot by name that
    /// holds the file, so an earlier one is reused when it holds the same files, else refused.
    fn plan(&self, commit: &str, blobs: &[Blob]) -> Result<Plan, AppError> {
        let repo_dir = format!("models--{}", self.repo.replace('/', "--"));
        let snapshots = self.hf_cache.join(&repo_dir).join("snapshots");
        let mut name = commit.to_owned();
        let older = registry_rows::find_in_snapshots(&snapshots, &self.file)
            .and_then(
                |found| match found.strip_prefix(&snapshots).ok()?.components().next()? {
                    Component::Normal(first) => first.to_str().map(str::to_owned),
                    _ => None,
                },
            )
            .filter(|first| first.as_str() < commit);
        if let Some(older) = older {
            let dir = snapshots.join(&older);
            let identical = blobs.iter().all(|blob| {
                std::fs::metadata(dir.join(&blob.path))
                    .is_ok_and(|found| blob.size.is_none_or(|size| size == found.len()))
            });
            if !identical {
                return Err(AppError::Conflict(format!(
                    "an older snapshot holds another {}; remove {} first",
                    self.file,
                    dir.display()
                )));
            }
            // The downloader still checks the SHA-256 of each reused file.
            name = older;
        }
        let dir = snapshots.join(&name);
        let dests: Vec<PathBuf> = blobs.iter().map(|blob| dir.join(&blob.path)).collect();
        let written = blobs
            .iter()
            .zip(&dests)
            .filter(|(_, dest)| !dest.exists())
            .map(|(blob, _)| format!("{repo_dir}/snapshots/{name}/{}", blob.path))
            .collect();
        Ok(Plan { dests, written })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn models(vars: &[(&str, &str)]) -> LocalModels {
        let vars = vars
            .iter()
            .map(|(key, value)| ((*key).to_owned(), (*value).to_owned()))
            .collect();
        LocalModels::new(&vars).unwrap()
    }

    #[tokio::test]
    async fn the_page_token_wins_over_the_variable_and_the_file() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("token");
        std::fs::write(&file, "from-file\n").unwrap();
        let home = dir.path().to_str().unwrap();
        let service = models(&[("HF_TOKEN", "from-env"), ("HF_HOME", home)]);
        assert_eq!(service.token().await.as_deref(), Some("from-env"));
        service.set_token(" from-page ").unwrap();
        assert_eq!(service.token().await.as_deref(), Some("from-page"));
        assert!(service.set_token("a b").is_err());
        service.set_token("").unwrap();
        assert_eq!(service.token().await.as_deref(), Some("from-env"));
        assert!(!format!("{service:?}").contains("from-env"));
        let by_home = models(&[("HF_HOME", home)]);
        assert_eq!(by_home.token().await.as_deref(), Some("from-file"));
        let by_path = models(&[("HF_TOKEN_PATH", file.to_str().unwrap())]);
        assert_eq!(by_path.token().await.as_deref(), Some("from-file"));
        let cache = dir.path().join(".cache").join("huggingface");
        std::fs::create_dir_all(&cache).unwrap();
        std::fs::write(cache.join("token"), "from-home").unwrap();
        let by_default = models(&[("USERPROFILE", home)]);
        assert_eq!(by_default.token().await.as_deref(), Some("from-home"));
        assert_eq!(models(&[]).token().await, None);
    }

    #[test]
    fn hugging_face_errors_keep_the_hub_key_meaning() {
        for (status, expected) in [(401, 403), (403, 403), (404, 404), (500, 502)] {
            let status = axum::http::StatusCode::from_u16(status).unwrap();
            assert_eq!(
                hf_error(HfError::Status(status)).status().as_u16(),
                expected
            );
        }
    }
}
