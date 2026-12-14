use std::collections::HashMap;
use std::time::Duration;

use reqwest::StatusCode;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::configs::ProfileConfig;
use crate::services::data_policy::DataPolicy;

pub const HOP_HEADER: &str = "x-llm-hub-hop";
pub const VIA_HEADER: &str = "x-llm-hub-via";
pub const MAX_HOPS: usize = 2;

#[derive(Debug, Clone, Default, Serialize)]
pub struct PeerSnapshot {
    pub reachable: bool,
    pub message: String,
    pub model_count: usize,
    pub models: Vec<String>,
    pub model_policies: HashMap<String, DataPolicy>,
    pub provider_health: Vec<Value>,
    pub smoke_status: Option<u16>,
    pub smoke_message: Option<String>,
}

impl PeerSnapshot {
    pub fn failed(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            ..Self::default()
        }
    }

    pub fn policy_for(&self, model: &str) -> DataPolicy {
        self.model_policies
            .get(model)
            .or_else(|| {
                self.model_policies
                    .get(model.split_once('/').map_or(model, |(_, bare)| bare))
            })
            .copied()
            .unwrap_or(DataPolicy::MayTrain)
    }
}

#[derive(Debug, Deserialize)]
struct ModelsResponse {
    data: Vec<PeerModel>,
}

#[derive(Debug, Deserialize)]
struct PeerModel {
    id: String,
}

/// Probe a registered peer and collect its public model and provider-health summaries.
pub async fn probe(client: &reqwest::Client, profile: &ProfileConfig) -> PeerSnapshot {
    let Some(peer) = &profile.peer else {
        return PeerSnapshot::failed("profile is not a peer");
    };
    let origin = match crate::configs::PeerConfig::normalize_url(&profile.base_url, peer.allow_lan)
    {
        Ok(url) => url,
        Err(error) => return PeerSnapshot::failed(error),
    };
    let api_base = crate::configs::PeerConfig::api_base_url(&origin);
    let request = |path: &str| {
        let base = if path.starts_with("/api/") || path == "/healthz" {
            origin.as_str()
        } else {
            api_base.as_str()
        };
        let mut request = client.get(format!("{base}{path}"));
        if !profile.api_key.is_empty() {
            request = request.bearer_auth(&profile.api_key);
        }
        request.timeout(Duration::from_secs(8))
    };

    let health = match request("/healthz").send().await {
        Ok(response) if response.status().is_success() => true,
        Ok(response) => return PeerSnapshot::failed(status_message("healthz", response.status())),
        Err(error) => return PeerSnapshot::failed(format!("peer health check failed: {error}")),
    };
    let models_response = match request("/models").send().await {
        Ok(response) => response,
        Err(error) => return PeerSnapshot::failed(format!("peer model check failed: {error}")),
    };
    if !models_response.status().is_success() {
        return PeerSnapshot::failed(status_message("/v1/models", models_response.status()));
    }
    if is_html_response(&models_response) {
        return PeerSnapshot::failed(html_response_message("/v1/models"));
    }
    let models = match models_response.json::<ModelsResponse>().await {
        Ok(body) => body
            .data
            .into_iter()
            .map(|model| model.id)
            .collect::<Vec<_>>(),
        Err(error) => {
            return PeerSnapshot::failed(format!("peer model response is invalid: {error}"));
        }
    };
    let (smoke_status, smoke_message) =
        match smoke_test(client, profile, &api_base, models.first()).await {
            Ok(result) => result,
            Err(error) => return PeerSnapshot::failed(error),
        };
    let provider_health = match request("/api/providers/health").send().await {
        Ok(response) if response.status().is_success() => response
            .json::<Value>()
            .await
            .ok()
            .and_then(|value| health_rows(&value))
            .unwrap_or_default(),
        _ => Vec::new(),
    };
    PeerSnapshot {
        reachable: health,
        message: "peer reachable".to_string(),
        model_count: models.len(),
        model_policies: policies_from_health(&provider_health, &models),
        models,
        provider_health,
        smoke_status,
        smoke_message,
    }
}

async fn smoke_test(
    client: &reqwest::Client,
    profile: &ProfileConfig,
    api_base: &str,
    model: Option<&String>,
) -> Result<(Option<u16>, Option<String>), String> {
    let Some(model) = model else {
        return Ok((None, Some("smoke SKIP: peer has no models".to_string())));
    };
    let body = serde_json::json!({
        "model": model,
        "messages": [{"role": "user", "content": "hi"}],
        "max_tokens": 1,
        "stream": false
    });
    let mut smoke = client
        .post(format!("{api_base}/chat/completions"))
        .json(&body)
        .timeout(Duration::from_secs(8));
    if !profile.api_key.is_empty() {
        smoke = smoke.bearer_auth(&profile.api_key);
    }
    match smoke.send().await {
        Ok(response) if is_html_response(&response) => {
            Err(html_response_message("/v1/chat/completions"))
        }
        Ok(response) if response.status().is_success() => Ok((
            Some(response.status().as_u16()),
            Some(format!("smoke PASS ({})", response.status())),
        )),
        Ok(response) => Err(status_message("/v1/chat/completions", response.status())),
        Err(error) => Err(format!("peer smoke call failed: {error}")),
    }
}

fn health_rows(value: &Value) -> Option<Vec<Value>> {
    value
        .get("providers")
        .and_then(Value::as_array)
        .or_else(|| value.as_array())
        .cloned()
}

fn policies_from_health(rows: &[Value], models: &[String]) -> HashMap<String, DataPolicy> {
    let mut policies = HashMap::new();
    for model in models {
        let bare = model.split_once('/').map_or(model.as_str(), |(_, id)| id);
        let policy = rows
            .iter()
            .filter(|row| provider_owns_model(row, model, bare))
            .filter_map(|row| row.get("data_policy").and_then(Value::as_str))
            .find_map(|value| DataPolicy::from_env(Some(value)))
            .unwrap_or(DataPolicy::MayTrain);
        policies.insert(model.clone(), policy);
        policies.insert(bare.to_string(), policy);
    }
    policies
}

fn provider_owns_model(row: &Value, qualified: &str, bare: &str) -> bool {
    row.get("models")
        .and_then(Value::as_array)
        .is_some_and(|models| {
            models
                .iter()
                .filter_map(Value::as_str)
                .any(|model| model == qualified || model == bare)
        })
        || row
            .get("profile")
            .and_then(Value::as_str)
            .is_some_and(|profile| qualified.starts_with(&format!("{profile}/")))
}

pub(crate) fn is_html_response(response: &reqwest::Response) -> bool {
    response
        .headers()
        .get(reqwest::header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .is_some_and(|value| {
            value
                .split(';')
                .next()
                .unwrap_or(value)
                .trim()
                .eq_ignore_ascii_case("text/html")
        })
}

pub(crate) fn html_response_message(path: &str) -> String {
    format!("peer {path} returned HTML; the URL points to a web page, not the API")
}

fn status_message(path: &str, status: StatusCode) -> String {
    if status == StatusCode::UNAUTHORIZED {
        format!("peer rejected the key at {path} (401)")
    } else {
        format!("peer {path} returned {status}")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use wiremock::matchers::{header, method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    fn profile(base_url: &str, peer: bool) -> ProfileConfig {
        ProfileConfig {
            name: "peer".into(),
            display_name: None,
            base_url: base_url.into(),
            api_key: "secret".into(),
            extra_headers: Vec::new(),
            timeout_ms: None,
            enabled: true,
            static_models: Vec::new(),
            pricing: crate::configs::TokenRates::default(),
            model_prices: HashMap::new(),
            managed: None,
            copilot: None,
            peer: peer.then_some(crate::configs::PeerConfig {
                enabled: true,
                allow_lan: false,
                smart_auto: false,
            }),
            keep_warm: false,
            exclude_models: Vec::new(),
            first_byte_timeout_ms: None,
            tuner: crate::configs::LocalTunerConfig::default(),
            local: None,
            budget_monthly_usd: None,
            quota_cooldown: None,
            bedrock_chat_cache: None,
            data_policy: DataPolicy::default(),
            provider: Some("peer".into()),
            known_quota_requests_per_day: None,
            extra_api_keys: Vec::new(),
        }
    }

    #[tokio::test]
    async fn probe_discovers_models_and_provider_policy() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/healthz"))
            .and(header("authorization", "Bearer secret"))
            .respond_with(ResponseTemplate::new(200))
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/v1/models"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "data": [{"id": "openai/model"}]
            })))
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path("/v1/chat/completions"))
            .and(header("authorization", "Bearer secret"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "id": "chatcmpl-1",
                "choices": []
            })))
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/api/providers/health"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "providers": [{"profile": "openai", "data_policy": "no-train"}]
            })))
            .mount(&server)
            .await;

        let snapshot = probe(&reqwest::Client::new(), &profile(&server.uri(), true)).await;
        assert!(snapshot.reachable);
        assert_eq!(snapshot.models, ["openai/model"]);
        assert_eq!(snapshot.model_count, 1);
        assert_eq!(snapshot.policy_for("openai/model"), DataPolicy::NoTrain);
        assert_eq!(snapshot.provider_health.len(), 1);
        assert_eq!(snapshot.smoke_status, Some(200));
        assert!(
            snapshot
                .smoke_message
                .as_deref()
                .is_some_and(|m| m.contains("PASS"))
        );
    }

    #[tokio::test]
    async fn probe_rejects_html_from_the_models_or_smoke_api() {
        for html_path in ["/v1/models", "/v1/chat/completions"] {
            let server = MockServer::start().await;
            Mock::given(method("GET"))
                .and(path("/healthz"))
                .respond_with(ResponseTemplate::new(200))
                .mount(&server)
                .await;
            Mock::given(method("GET"))
                .and(path("/v1/models"))
                .respond_with(if html_path == "/v1/models" {
                    ResponseTemplate::new(200).set_body_raw("<html>UI</html>", "text/html")
                } else {
                    ResponseTemplate::new(200).set_body_json(json!({"data": [{"id": "model"}]}))
                })
                .mount(&server)
                .await;
            if html_path == "/v1/chat/completions" {
                Mock::given(method("POST"))
                    .and(path("/v1/chat/completions"))
                    .respond_with(
                        ResponseTemplate::new(200).set_body_raw("<html>UI</html>", "text/html"),
                    )
                    .mount(&server)
                    .await;
            }

            let snapshot = probe(&reqwest::Client::new(), &profile(&server.uri(), true)).await;
            assert!(!snapshot.reachable);
            assert!(
                snapshot.message.contains("web page, not the API"),
                "{html_path}: {}",
                snapshot.message
            );
        }
    }

    #[tokio::test]
    async fn probe_reports_non_peer_and_upstream_failures() {
        let client = reqwest::Client::new();
        let snapshot = probe(&client, &profile("https://peer.example", false)).await;
        assert_eq!(snapshot.message, "profile is not a peer");

        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/healthz"))
            .respond_with(ResponseTemplate::new(401))
            .mount(&server)
            .await;
        let snapshot = probe(&client, &profile(&server.uri(), true)).await;
        assert!(snapshot.message.contains("401"));
    }

    #[tokio::test]
    async fn probe_rejects_bad_models_and_tolerates_bad_optional_health() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/healthz"))
            .respond_with(ResponseTemplate::new(200))
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/v1/models"))
            .respond_with(ResponseTemplate::new(200).set_body_string("not-json"))
            .mount(&server)
            .await;

        let snapshot = probe(&reqwest::Client::new(), &profile(&server.uri(), true)).await;
        assert!(snapshot.message.contains("invalid"));
    }

    #[test]
    fn missing_policy_is_may_train() {
        let models = vec!["openai/model".to_string()];
        assert_eq!(
            policies_from_health(&[], &models).get("model"),
            Some(&DataPolicy::MayTrain)
        );
    }

    #[test]
    fn status_errors_redact_credentials() {
        assert_eq!(
            status_message("/v1/models", StatusCode::UNAUTHORIZED),
            "peer rejected the key at /v1/models (401)"
        );
        assert!(!status_message("/v1/models", StatusCode::UNAUTHORIZED).contains("secret"));
    }

    #[test]
    fn malformed_health_fails_closed_to_may_train() {
        assert!(health_rows(&json!({"providers": "not-an-array"})).is_none());
        let policies = policies_from_health(&[], &["provider/model".into()]);
        assert_eq!(policies.get("model"), Some(&DataPolicy::MayTrain));
    }

    #[test]
    fn nested_remote_models_keep_the_exact_policy_key() {
        let rows = vec![json!({
            "data_policy": "no-train",
            "models": ["provider/org/model"]
        })];
        let policies = policies_from_health(&rows, &["provider/org/model".into()]);
        assert_eq!(
            policies.get("provider/org/model"),
            Some(&DataPolicy::NoTrain)
        );
    }

    #[test]
    fn provider_health_sets_model_policy() {
        let rows = vec![json!({
            "profile": "openai",
            "data_policy": "no-train",
            "models": ["openai/model"]
        })];
        let models = vec!["openai/model".to_string()];
        assert_eq!(
            policies_from_health(&rows, &models).get("model"),
            Some(&DataPolicy::NoTrain)
        );
    }
}
