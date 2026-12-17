//! `/s/{session}/v1/*` and `/api/sessions/by-id/{session}` over an in-process hub with a
//! persistent store and a mocked upstream.

use std::collections::HashMap;
use std::time::Duration;

use serde_json::{Value, json};
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

use crate::hub::{InProcessHub, start_hub_with_dir};

const KEY: &str = "session-path-key";
const SESSION: &str = "run-a1.node_2";

async fn start_hub(upstream: &MockServer) -> (InProcessHub, String) {
    let dir = tempfile::tempdir().unwrap().keep();
    let vars = HashMap::from([
        ("LLM_HUB_PERSISTENT".to_owned(), "true".to_owned()),
        ("LLM_HUB_STORE".to_owned(), "sqlite".to_owned()),
        (
            "LLM_HUB_STORE_PATH".to_owned(),
            dir.join("hub.db").display().to_string(),
        ),
        ("LLM_HUB_MASTER_KEY".to_owned(), KEY.to_owned()),
        ("LLM_HUB_PROFILES".to_owned(), "local".to_owned()),
        ("LLM_HUB_LOCAL_BASE_URL".to_owned(), upstream.uri()),
    ]);
    start_hub_with_dir(&dir, vars).await
}

async fn mock_upstream() -> MockServer {
    let upstream = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/models"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "object": "list", "data": [{"id": "good", "object": "model"}]
        })))
        .mount(&upstream)
        .await;
    Mock::given(method("GET"))
        .and(path("/models/good"))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(json!({"id": "good", "object": "model"})),
        )
        .mount(&upstream)
        .await;
    Mock::given(method("POST"))
        .and(path("/chat/completions"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "choices": [{"message": {"role": "assistant", "content": "hi"}}],
            "usage": {"prompt_tokens": 100, "completion_tokens": 20}
        })))
        .mount(&upstream)
        .await;
    upstream
}

/// Request rows are written by a background task, so poll until the session has `requests` rows.
async fn session_when_recorded(client: &reqwest::Client, url: &str, requests: u64) -> Value {
    for _ in 0..500 {
        let response = client.get(url).bearer_auth(KEY).send().await.unwrap();
        if response.status() == reqwest::StatusCode::OK {
            let body: Value = response.json().await.unwrap();
            if body["summary"]["requests"].as_u64() >= Some(requests) {
                return body;
            }
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    panic!("session never recorded at {url}");
}

#[tokio::test]
async fn path_session_names_the_request_rows_and_the_by_id_route_reads_them() {
    let upstream = mock_upstream().await;
    let (_hub, base) = start_hub(&upstream).await;
    let client = reqwest::Client::new();

    let models = client
        .get(format!("{base}/s/{SESSION}/v1/models"))
        .bearer_auth(KEY)
        .send()
        .await
        .unwrap();
    assert_eq!(models.status(), 200);
    let models: Value = models.json().await.unwrap();
    assert!(
        models["data"]
            .as_array()
            .unwrap()
            .iter()
            .any(|m| m["id"] == "local/good"),
        "{models}"
    );

    let one_model = client
        .get(format!("{base}/s/{SESSION}/v1/models/local/good"))
        .bearer_auth(KEY)
        .send()
        .await
        .unwrap();
    assert_eq!(one_model.status(), 200);

    let chat = client
        .post(format!("{base}/s/{SESSION}/v1/chat/completions"))
        .bearer_auth(KEY)
        .json(&json!({"model": "local/good", "messages": [{"role": "user", "content": "hi"}]}))
        .send()
        .await
        .unwrap();
    assert_eq!(chat.status(), 200);
    let forwarded = upstream.received_requests().await.unwrap();
    let completion = forwarded
        .iter()
        .find(|r| r.url.path() == "/chat/completions")
        .unwrap();
    assert!(!completion.headers.contains_key("x-llm-hub-session-id"));

    let detail = session_when_recorded(
        &client,
        &format!("{base}/api/sessions/by-id/{SESSION}?range=1d"),
        2,
    )
    .await;
    // The single-model GET and the chat call both record a row; the model list does not.
    assert_eq!(detail["summary"]["requests"], 2);
    assert!(detail["summary"]["cost_usd"].is_number(), "{detail}");

    let by_worker = client
        .get(format!(
            "{base}/api/sessions/{}",
            detail["summary"]["worker"].as_str().unwrap()
        ))
        .bearer_auth(KEY)
        .send()
        .await
        .unwrap();
    assert_eq!(by_worker.status(), 200);
    let by_worker: Value = by_worker.json().await.unwrap();
    assert_eq!(by_worker["summary"], detail["summary"]);
}

#[tokio::test]
async fn session_routes_answer_400_401_and_404() {
    let upstream = mock_upstream().await;
    let (_hub, base) = start_hub(&upstream).await;
    let client = reqwest::Client::new();

    let invalid = client
        .get(format!("{base}/s/bad:id/v1/models"))
        .bearer_auth(KEY)
        .send()
        .await
        .unwrap();
    assert_eq!(invalid.status(), 400);

    let no_key = client
        .get(format!("{base}/s/{SESSION}/v1/models"))
        .send()
        .await
        .unwrap();
    assert_eq!(no_key.status(), 401);

    let no_key_by_id = client
        .get(format!("{base}/api/sessions/by-id/{SESSION}"))
        .send()
        .await
        .unwrap();
    assert_eq!(no_key_by_id.status(), 401);

    let unknown = client
        .get(format!("{base}/api/sessions/by-id/never-seen"))
        .bearer_auth(KEY)
        .send()
        .await
        .unwrap();
    assert_eq!(unknown.status(), 404);
}
