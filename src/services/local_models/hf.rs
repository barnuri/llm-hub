//! Hugging Face: repository search, GGUF file listing and download URLs.

use std::collections::BTreeMap;
use std::fmt;
use std::time::Duration;

use reqwest::{StatusCode, Url};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use utoipa::ToSchema;

use crate::services::http_client;

const DEFAULT_ENDPOINT: &str = "https://huggingface.co";
const API_TIMEOUT: Duration = Duration::from_secs(30);
const SEARCH_LIMIT: &str = "30";
const GGUF_SUFFIX: &str = ".gguf";

/// One repository of a search result.
#[derive(Debug, Serialize, ToSchema)]
pub struct HfRepo {
    pub repo: String,
    pub downloads: Option<u64>,
    pub likes: Option<u64>,
    /// `false`, or the gate kind as text.
    #[schema(value_type = Object)]
    pub gated: Value,
}

/// One downloadable model of a repository. A split model is one entry, named after its first shard.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, ToSchema)]
pub struct HfFile {
    pub name: String,
    /// The total size of all shards, `null` when Hugging Face does not report it.
    pub size_bytes: Option<u64>,
    pub quant: Option<String>,
    pub shards: u32,
}

/// A file of a repository snapshot.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Blob {
    pub path: String,
    pub size: Option<u64>,
    /// The SHA-256 of an LFS file.
    pub sha256: Option<String>,
}

/// The files of a repository at one commit.
#[derive(Debug)]
pub struct Snapshot {
    pub commit: String,
    pub blobs: Vec<Blob>,
}

impl Snapshot {
    /// The GGUF models in name order, each with its files in shard order. A split model with a
    /// missing shard is left out.
    pub fn models(&self) -> Vec<(HfFile, Vec<&Blob>)> {
        let mut models = Vec::new();
        let mut splits: BTreeMap<(&str, u32), BTreeMap<u32, &Blob>> = BTreeMap::new();
        for blob in &self.blobs {
            let Some(stem) = gguf_stem(&blob.path) else {
                continue;
            };
            match shard_of(stem) {
                Some((prefix, index, total)) => {
                    splits
                        .entry((prefix, total))
                        .or_default()
                        .insert(index, blob);
                }
                None => models.push(model(stem, vec![blob])),
            }
        }
        for ((prefix, total), shards) in splits {
            if shards.keys().copied().eq(1..=total) {
                models.push(model(prefix, shards.into_values().collect()));
            }
        }
        models.sort_by(|a, b| a.0.name.cmp(&b.0.name));
        models
    }
}

fn model<'a>(stem: &str, blobs: Vec<&'a Blob>) -> (HfFile, Vec<&'a Blob>) {
    let file = HfFile {
        name: blobs
            .first()
            .map(|blob| blob.path.clone())
            .unwrap_or_default(),
        size_bytes: blobs.iter().map(|blob| blob.size).sum(),
        quant: quant_of(stem),
        shards: u32::try_from(blobs.len()).unwrap_or(u32::MAX),
    };
    (file, blobs)
}

fn gguf_stem(path: &str) -> Option<&str> {
    let split = path.len().checked_sub(GGUF_SUFFIX.len())?;
    let (stem, suffix) = path.split_at_checked(split)?;
    suffix.eq_ignore_ascii_case(GGUF_SUFFIX).then_some(stem)
}

/// Splits `<prefix>-00001-of-00003` into the prefix, the index and the total.
fn shard_of(stem: &str) -> Option<(&str, u32, u32)> {
    let (head, total) = stem.rsplit_once("-of-")?;
    let (prefix, index) = head.rsplit_once('-')?;
    let number = |text: &str| {
        (text.len() == 5 && text.bytes().all(|b| b.is_ascii_digit()))
            .then(|| text.parse::<u32>().ok())
            .flatten()
    };
    Some((prefix, number(index)?, number(total)?))
}

/// The quantization tag of a file stem, such as `Q4_K_M`, `IQ3_XS` or `F16`.
fn quant_of(stem: &str) -> Option<String> {
    let name = stem.rsplit('/').next()?;
    name.rsplit(['-', '.']).find_map(|token| {
        let upper = token.to_ascii_uppercase();
        let start = std::iter::once(0)
            .chain(upper.match_indices('_').map(|(at, _)| at + 1))
            .find(|&at| is_quant(&upper[at..]))?;
        Some(upper[start..].to_owned())
    })
}

fn is_quant(text: &str) -> bool {
    let first = text.split('_').next().unwrap_or_default();
    if matches!(first, "F16" | "F32" | "BF16") {
        return true;
    }
    first
        .strip_prefix("IQ")
        .or_else(|| first.strip_prefix('Q'))
        .is_some_and(|rest| !rest.is_empty() && rest.bytes().all(|b| b.is_ascii_digit()))
}

/// Accepts `name` or `org/name`, safe as a registry column and as a folder name.
pub fn is_safe_repo(repo: &str) -> bool {
    is_safe_path(repo) && repo.split('/').count() <= 2
}

/// Accepts a relative file path that stays inside its folder and fits a registry column.
pub fn is_safe_path(path: &str) -> bool {
    !path.chars().any(|c| c.is_control() || "|\\:?#".contains(c))
        && path.trim() == path
        && path.split('/').all(|part| !matches!(part, "" | "." | ".."))
}

/// Why a Hugging Face call failed.
#[derive(Debug)]
pub enum HfError {
    Status(StatusCode),
    Http(reqwest::Error),
    BadCommit,
}

impl fmt::Display for HfError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Status(status) => write!(f, "Hugging Face answered {status}"),
            Self::Http(error) => write!(f, "the request to Hugging Face failed: {error}"),
            Self::BadCommit => f.write_str("Hugging Face sent no valid commit"),
        }
    }
}

impl std::error::Error for HfError {}

impl From<reqwest::Error> for HfError {
    fn from(error: reqwest::Error) -> Self {
        Self::Http(error.without_url())
    }
}

#[derive(Deserialize)]
struct SearchHit {
    id: String,
    downloads: Option<u64>,
    likes: Option<u64>,
    #[serde(default)]
    gated: Value,
}

#[derive(Deserialize)]
struct RepoInfo {
    sha: String,
    #[serde(default)]
    siblings: Vec<Sibling>,
}

#[derive(Deserialize)]
struct Sibling {
    rfilename: String,
    size: Option<u64>,
    lfs: Option<Lfs>,
}

#[derive(Deserialize)]
struct Lfs {
    sha256: Option<String>,
    size: Option<u64>,
}

/// The Hugging Face API client.
#[derive(Debug, Clone)]
pub struct HfClient {
    client: reqwest::Client,
    base: Url,
}

impl HfClient {
    /// `endpoint` replaces `https://huggingface.co`, as `HF_ENDPOINT` does for the Python tools.
    ///
    /// # Errors
    /// Returns a message when the HTTP client cannot be built.
    pub fn new(endpoint: Option<&str>) -> Result<Self, String> {
        let base = endpoint
            .map(str::trim)
            .filter(|url| !url.is_empty())
            .and_then(|url| {
                let parsed = Url::parse(url).ok().filter(|url| !url.cannot_be_a_base());
                if parsed.is_none() {
                    tracing::warn!("HF_ENDPOINT is not a URL; using {DEFAULT_ENDPOINT}");
                }
                parsed
            })
            .map_or_else(|| Url::parse(DEFAULT_ENDPOINT), Ok)
            .map_err(|error| error.to_string())?;
        // reqwest drops `Authorization` when a redirect leaves the host.
        let client = http_client::builder()
            .timeout(API_TIMEOUT)
            .build()
            .map_err(|error| error.to_string())?;
        Ok(Self { client, base })
    }

    fn url<'a>(&self, segments: impl IntoIterator<Item = &'a str>) -> Url {
        let mut url = self.base.clone();
        // The constructor refuses a URL that cannot be a base.
        if let Ok(mut path) = url.path_segments_mut() {
            path.pop_if_empty().extend(segments);
        }
        url
    }

    async fn get<T: DeserializeOwned>(&self, url: Url, token: Option<&str>) -> Result<T, HfError> {
        let mut request = self.client.get(url);
        if let Some(token) = token {
            request = request.bearer_auth(token);
        }
        let response = request.send().await?;
        if !response.status().is_success() {
            return Err(HfError::Status(response.status()));
        }
        Ok(response.json().await?)
    }

    /// The most downloaded repositories that match `term` and carry the `format` tag.
    ///
    /// # Errors
    /// See [`HfError`].
    pub async fn search(
        &self,
        term: &str,
        format: &str,
        token: Option<&str>,
    ) -> Result<Vec<HfRepo>, HfError> {
        let mut url = self.url(["api", "models"]);
        url.query_pairs_mut()
            .append_pair("search", term)
            .append_pair("filter", format)
            .append_pair("sort", "downloads")
            .append_pair("direction", "-1")
            .append_pair("limit", SEARCH_LIMIT);
        let hits: Vec<SearchHit> = self.get(url, token).await?;
        Ok(hits
            .into_iter()
            .map(|hit| HfRepo {
                repo: hit.id,
                downloads: hit.downloads,
                likes: hit.likes,
                gated: hit.gated,
            })
            .collect())
    }

    /// The files of `repo` at its current commit. The caller checks [`is_safe_repo`] first.
    ///
    /// # Errors
    /// See [`HfError`].
    pub async fn snapshot(&self, repo: &str, token: Option<&str>) -> Result<Snapshot, HfError> {
        let mut url = self.url(["api", "models"].into_iter().chain(repo.split('/')));
        url.query_pairs_mut().append_pair("blobs", "true");
        let info: RepoInfo = self.get(url, token).await?;
        // The commit becomes a folder name.
        if info.sha.is_empty() || !info.sha.bytes().all(|b| b.is_ascii_alphanumeric()) {
            return Err(HfError::BadCommit);
        }
        let blobs = info
            .siblings
            .into_iter()
            .filter(|file| is_safe_path(&file.rfilename))
            .map(|file| Blob {
                path: file.rfilename,
                size: file.lfs.as_ref().and_then(|lfs| lfs.size).or(file.size),
                sha256: file.lfs.and_then(|lfs| lfs.sha256),
            })
            .collect();
        Ok(Snapshot {
            commit: info.sha,
            blobs,
        })
    }

    /// The download URL of `file` at `commit`.
    pub fn resolve_url(&self, repo: &str, commit: &str, file: &str) -> String {
        let segments = repo
            .split('/')
            .chain(["resolve", commit])
            .chain(file.split('/'));
        self.url(segments).into()
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;
    use wiremock::matchers::{header, path, query_param};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    use super::*;

    fn blob(path: &str, size: u64) -> Blob {
        Blob {
            path: path.to_owned(),
            size: Some(size),
            sha256: None,
        }
    }

    #[test]
    fn shards_group_into_one_entry_and_incomplete_splits_are_left_out() {
        let snapshot = Snapshot {
            commit: "abc".into(),
            blobs: vec![
                blob("README.md", 1),
                blob("q/m-Q4_K_M-00002-of-00002.gguf", 3),
                blob("q/m-Q4_K_M-00001-of-00002.gguf", 2),
                blob("broken-00001-of-00003.gguf", 2),
                blob("m.IQ3_XS.GGUF", 7),
            ],
        };
        let models = snapshot.models();
        let files: Vec<&HfFile> = models.iter().map(|(file, _)| file).collect();
        assert_eq!(files.len(), 2);
        assert_eq!(files[0].name, "m.IQ3_XS.GGUF");
        assert_eq!(files[0].quant.as_deref(), Some("IQ3_XS"));
        assert_eq!(files[1].name, "q/m-Q4_K_M-00001-of-00002.gguf");
        assert_eq!((files[1].size_bytes, files[1].shards), (Some(5), 2));
        assert_eq!(files[1].quant.as_deref(), Some("Q4_K_M"));
        assert_eq!(models[1].1[1].path, "q/m-Q4_K_M-00002-of-00002.gguf");
    }

    #[test]
    fn the_quant_comes_from_the_file_name() {
        for (stem, quant) in [
            ("Qwen3_32B_Q8_0", Some("Q8_0")),
            ("model-f16", Some("F16")),
            ("model_q4_0", Some("Q4_0")),
            ("Qwen-chat", None),
        ] {
            assert_eq!(quant_of(stem).as_deref(), quant, "{stem}");
        }
    }

    #[test]
    fn unsafe_names_are_refused() {
        assert!(is_safe_repo("org/name"));
        assert!(is_safe_path("a/b.gguf"));
        for bad in [
            "", "/a", "a//b", "../a", "a/..", "a|b", "a\nb", "a\\b", "C:/a", " a",
        ] {
            assert!(!is_safe_path(bad), "{bad:?}");
        }
        assert!(!is_safe_repo("a/b/c"));
    }

    #[tokio::test]
    async fn search_and_snapshot_read_the_api() {
        let server = MockServer::start().await;
        Mock::given(path("/api/models"))
            .and(query_param("search", "qwen"))
            .and(query_param("filter", "gguf"))
            .and(header("authorization", "Bearer tok"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!([
                { "id": "o/r", "downloads": 3, "likes": 1, "gated": "auto" },
                { "id": "o/s" }
            ])))
            .mount(&server)
            .await;
        Mock::given(path("/api/models/o/r"))
            .and(query_param("blobs", "true"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "sha": "abc123",
                "siblings": [
                    { "rfilename": "a.gguf", "size": 9, "lfs": { "sha256": "ff", "size": 10 } },
                    { "rfilename": "../x.gguf" }
                ]
            })))
            .mount(&server)
            .await;
        let client = HfClient::new(Some(&server.uri())).unwrap();
        let repos = client.search("qwen", "gguf", Some("tok")).await.unwrap();
        assert_eq!(repos.len(), 2);
        assert_eq!(repos[0].gated, json!("auto"));
        let snapshot = client.snapshot("o/r", None).await.unwrap();
        assert_eq!(snapshot.commit, "abc123");
        assert_eq!(
            snapshot.blobs,
            [Blob {
                path: "a.gguf".into(),
                size: Some(10),
                sha256: Some("ff".into()),
            }]
        );
        assert_eq!(
            client.resolve_url("o/r", "abc123", "q/a b.gguf"),
            format!("{}/o/r/resolve/abc123/q/a%20b.gguf", server.uri())
        );
    }

    #[tokio::test]
    async fn errors_name_the_status_and_hide_the_url() {
        let server = MockServer::start().await;
        Mock::given(path("/api/models/o/bad"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({ "sha": "../x" })))
            .mount(&server)
            .await;
        let client = HfClient::new(Some(&server.uri())).unwrap();
        let missing = client.snapshot("o/none", None).await.unwrap_err();
        assert!(matches!(missing, HfError::Status(StatusCode::NOT_FOUND)));
        let commit = client.snapshot("o/bad", None).await.unwrap_err();
        assert!(matches!(commit, HfError::BadCommit));
        let down = HfClient::new(Some("http://127.0.0.1:1")).unwrap();
        let error = down.search("secret", "gguf", None).await.unwrap_err();
        assert!(!error.to_string().contains("secret"));
        for error in [missing, commit, error] {
            assert!(!error.to_string().is_empty());
        }
    }

    #[tokio::test]
    async fn the_token_does_not_follow_a_redirect_to_another_host() {
        let other = MockServer::start().await;
        Mock::given(path("/moved"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({ "sha": "a" })))
            .mount(&other)
            .await;
        let server = MockServer::start().await;
        Mock::given(path("/api/models/o/r"))
            .respond_with(
                ResponseTemplate::new(302)
                    .insert_header("location", format!("{}/moved", other.uri()).as_str()),
            )
            .mount(&server)
            .await;
        let client = HfClient::new(Some(&server.uri())).unwrap();
        client.snapshot("o/r", Some("tok")).await.unwrap();
        let requests = other.received_requests().await.unwrap();
        assert!(!requests[0].headers.contains_key("authorization"));
    }

    #[test]
    fn a_bad_endpoint_falls_back_to_hugging_face() {
        for endpoint in [None, Some(""), Some("not a url")] {
            let client = HfClient::new(endpoint).unwrap();
            assert_eq!(client.base.as_str(), "https://huggingface.co/");
        }
    }
}
