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
    let endpoint = HubEndpoint::from_lookup(|name| std::env::var(name).ok());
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
            let cutoff: Cutoff = decode(response, StatusCode::CREATED).await?;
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
    use super::*;

    #[test]
    fn usage_names_all_commands() {
        assert!(USAGE.contains("add --scope"));
        assert!(USAGE.contains("list"));
        assert!(USAGE.contains("remove ID"));
    }
}
