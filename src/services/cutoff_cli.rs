use reqwest::StatusCode;
use serde_json::{Value, json};

use crate::schemas::cutoff::Cutoff;
use crate::services::launch::hub_endpoint::HubEndpoint;

const USAGE: &str = "usage: llm-hub cutoff <add --scope NAME --at TIME|list|remove ID>";

/// Runs one cutoff CLI command against the configured hub API.
///
/// # Errors
/// Returns an error when arguments, transport, or the API response are invalid.
pub async fn run(args: &[String]) -> Result<(), String> {
    run_with_lookup(args, |name| std::env::var(name).ok()).await
}

async fn run_with_lookup(
    args: &[String],
    lookup: impl Fn(&str) -> Option<String>,
) -> Result<(), String> {
    let endpoint = HubEndpoint::from_lookup(lookup);
    let client = crate::services::http_client::builder()
        .build()
        .map_err(|error| error.to_string())?;
    match args {
        [action, flag_scope, scope, flag_at, at]
            if action == "add" && flag_scope == "--scope" && flag_at == "--at" =>
        {
            let response = client
                .post(format!("{}/api/cutoffs", endpoint.url()))
                .bearer_auth(endpoint.api_key())
                .json(&json!({"scope": scope, "at": at}))
                .send()
                .await
                .map_err(|error| error.to_string())?;
            let cutoff: Cutoff = decode(response, StatusCode::OK).await?;
            println!(
                "{}",
                serde_json::to_string_pretty(&cutoff).map_err(|error| error.to_string())?
            );
        }
        [action] if action == "list" => {
            let response = client
                .get(format!("{}/api/cutoffs", endpoint.url()))
                .bearer_auth(endpoint.api_key())
                .send()
                .await
                .map_err(|error| error.to_string())?;
            let cutoffs: Vec<Cutoff> = decode(response, StatusCode::OK).await?;
            println!(
                "{}",
                serde_json::to_string_pretty(&cutoffs).map_err(|error| error.to_string())?
            );
        }
        [action, id] if action == "remove" => {
            let response = client
                .delete(format!("{}/api/cutoffs/{id}", endpoint.url()))
                .bearer_auth(endpoint.api_key())
                .send()
                .await
                .map_err(|error| error.to_string())?;
            let removed: Value = decode(response, StatusCode::OK).await?;
            println!(
                "{}",
                serde_json::to_string_pretty(&removed).map_err(|error| error.to_string())?
            );
        }
        _ => return Err(USAGE.to_owned()),
    }
    Ok(())
}

async fn decode<T>(response: reqwest::Response, expected: StatusCode) -> Result<T, String>
where
    T: serde::de::DeserializeOwned,
{
    let status = response.status();
    let bytes = response.bytes().await.map_err(|error| error.to_string())?;
    if status != expected {
        return Err(format!(
            "hub returned {status}: {}",
            String::from_utf8_lossy(&bytes)
        ));
    }
    serde_json::from_slice(&bytes).map_err(|error| error.to_string())
}

#[cfg(test)]
mod tests {
    use wiremock::matchers::{body_json, header, method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    use super::*;

    fn lookup<'a>(url: &'a str) -> impl Fn(&str) -> Option<String> + 'a {
        move |name| match name {
            "LLM_HUB_URL" => Some(url.to_owned()),
            "LLM_HUB_API_KEY" => Some("key-1".to_owned()),
            _ => None,
        }
    }

    fn args(values: &[&str]) -> Vec<String> {
        values.iter().map(|value| (*value).to_owned()).collect()
    }

    fn cutoff() -> Value {
        json!({
            "id": "cutoff-1",
            "scope": "copilot",
            "at": "2026-12-01T01:00:00Z",
            "active": false
        })
    }

    #[test]
    fn usage_names_all_commands() {
        assert!(USAGE.contains("add --scope"));
        assert!(USAGE.contains("list"));
        assert!(USAGE.contains("remove ID"));
    }

    #[tokio::test]
    async fn add_sends_scope_and_time() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/api/cutoffs"))
            .and(header("authorization", "Bearer key-1"))
            .and(body_json(json!({"scope": "copilot", "at": "+1h"})))
            .respond_with(ResponseTemplate::new(200).set_body_json(cutoff()))
            .mount(&server)
            .await;

        run_with_lookup(
            &args(&["add", "--scope", "copilot", "--at", "+1h"]),
            lookup(&server.uri()),
        )
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn list_and_remove_use_the_cutoff_api() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/api/cutoffs"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!([cutoff()])))
            .expect(1)
            .mount(&server)
            .await;
        Mock::given(method("DELETE"))
            .and(path("/api/cutoffs/cutoff-1"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({"removed": "cutoff-1"})))
            .expect(1)
            .mount(&server)
            .await;

        run_with_lookup(&args(&["list"]), lookup(&server.uri()))
            .await
            .unwrap();
        run_with_lookup(&args(&["remove", "cutoff-1"]), lookup(&server.uri()))
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn command_reports_usage_and_api_errors() {
        let error = run_with_lookup(&args(&["unknown"]), |_| None)
            .await
            .unwrap_err();
        assert_eq!(error, USAGE);

        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .respond_with(ResponseTemplate::new(500).set_body_string("nope"))
            .mount(&server)
            .await;
        let error = run_with_lookup(&args(&["list"]), lookup(&server.uri()))
            .await
            .unwrap_err();
        assert_eq!(error, "hub returned 500 Internal Server Error: nope");
    }

    #[tokio::test]
    async fn command_rejects_invalid_json() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .respond_with(ResponseTemplate::new(200).set_body_string("not-json"))
            .mount(&server)
            .await;

        assert!(
            run_with_lookup(&args(&["list"]), lookup(&server.uri()))
                .await
                .is_err()
        );
    }
}
