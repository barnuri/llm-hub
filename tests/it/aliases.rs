//! Model aliases over a hub with a persistent store and a mocked upstream.
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    reason = "Integration tests fail by panicking"
)]

use std::collections::HashMap;
use std::path::Path;
use std::time::Duration;

use serde_json::{Value, json};
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

use crate::hub::{InProcessHub, start_hub_with_dir};

const MODELS: [&str; 2] = ["m", "m2"];

async fn upstream() -> MockServer {
    let upstream = MockServer::start().await;
    let data: Vec<Value> = MODELS
        .iter()
        .map(|id| json!({"id": id, "object": "model"}))
        .collect();
    Mock::given(method("GET"))
        .and(path("/models"))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(json!({"object": "list", "data": data})),
        )
        .mount(&upstream)
        .await;
    for id in MODELS {
        Mock::given(method("GET"))
            .and(path(format!("/models/{id}")))
            .respond_with(
                ResponseTemplate::new(200).set_body_json(json!({"id": id, "object": "model"})),
            )
            .mount(&upstream)
            .await;
    }
    Mock::given(method("POST"))
        .and(path("/chat/completions"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "choices": [{"message": {"role": "assistant", "content": "ok"}}],
            "usage": {"prompt_tokens": 1, "completion_tokens": 1}
        })))
        .mount(&upstream)
        .await;
    upstream
}

fn hub_vars(dir: &Path, base: &str, persistent: bool) -> HashMap<String, String> {
    HashMap::from([
        ("LLM_HUB_PERSISTENT".to_owned(), persistent.to_string()),
        ("LLM_HUB_STORE".to_owned(), "sqlite".to_owned()),
        (
            "LLM_HUB_STORE_PATH".to_owned(),
            dir.join("hub.db").display().to_string(),
        ),
        ("LLM_HUB_PROFILES".to_owned(), "up".to_owned()),
        ("LLM_HUB_UP_BASE_URL".to_owned(), base.to_owned()),
    ])
}

async fn create_alias(
    client: &reqwest::Client,
    base: &str,
    name: &str,
    target: &str,
) -> reqwest::Response {
    client
        .post(format!("{base}/api/aliases"))
        .json(&json!({"name": name, "target": target}))
        .send()
        .await
        .unwrap()
}

async fn chat_by_alias(client: &reqwest::Client, base: &str, model: &str) -> reqwest::Response {
    client
        .post(format!("{base}/v1/chat/completions"))
        .json(&json!({
            "model": model,
            "messages": [{"role": "user", "content": "hi"}]
        }))
        .send()
        .await
        .unwrap()
}

fn alias_entry<'a>(models: &'a Value, id: &str) -> Option<&'a Value> {
    models["data"]
        .as_array()?
        .iter()
        .find(|model| model["id"] == id)
}

async fn wait_stopped(client: &reqwest::Client, base: &str) {
    for _ in 0..200 {
        if client
            .get(format!("{base}/healthz"))
            .send()
            .await
            .is_err()
        {
            return;
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    panic!("hub {base} did not stop");
}

#[tokio::test]
async fn an_alias_resolves_on_every_route_and_is_listed() {
    let upstream = upstream().await;
    let dir = tempfile::tempdir().unwrap();
    let (_hub, base) = start_hub_with_dir(
        dir.path(),
        hub_vars(dir.path(), &upstream.uri(), true),
    )
    .await;
    let client = reqwest::Client::new();

    let created = create_alias(&client, &base, "opus", "up/m").await;
    assert_eq!(created.status(), 200);
    let body: Value = created.json().await.unwrap();
    assert_eq!(body["name"], "opus");
    assert_eq!(body["target"], "up/m");

    let models: Value = client
        .get(format!("{base}/v1/models"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let alias = alias_entry(&models, "opus").expect("the alias must be listed");
    assert_eq!(alias["llm_hub_alias"], true);
    assert_eq!(alias["llm_hub_alias_target"], "up/m");

    let chat = chat_by_alias(&client, &base, "opus").await;
    assert_eq!(chat.status(), 200);
    let chats: Vec<_> = upstream
        .received_requests()
        .await
        .unwrap()
        .into_iter()
        .filter(|request| request.url.path() == "/chat/completions")
        .collect();
    assert_eq!(chats.len(), 1);
    assert_eq!(chats[0].body_json::<Value>().unwrap()["model"], "m");

    let one: reqwest::Response = client
        .get(format!("{base}/v1/models/opus"))
        .send()
        .await
        .unwrap();
    assert_eq!(one.status(), 200);
    let fetched: Vec<_> = upstream
        .received_requests()
        .await
        .unwrap()
        .into_iter()
        .filter(|request| request.url.path() == "/models/m")
        .collect();
    assert_eq!(fetched.len(), 1);

    let updated = client
        .put(format!("{base}/api/aliases/opus"))
        .json(&json!({"target": "up/m2"}))
        .send()
        .await
        .unwrap();
    assert_eq!(updated.status(), 200);
    let models: Value = client
        .get(format!("{base}/v1/models"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(
        alias_entry(&models, "opus").unwrap()["llm_hub_alias_target"],
        "up/m2"
    );

    let deleted = client
        .delete(format!("{base}/api/aliases/opus"))
        .send()
        .await
        .unwrap();
    assert_eq!(deleted.status(), 200);
    let models: Value = client
        .get(format!("{base}/v1/models"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(alias_entry(&models, "opus").is_none());
    assert_eq!(chat_by_alias(&client, &base, "opus").await.status(), 400);
}

#[tokio::test]
async fn alias_admin_rejects_invalid_names_targets_and_unknown_rows() {
    let upstream = upstream().await;
    let dir = tempfile::tempdir().unwrap();
    let (_hub, base) = start_hub_with_dir(
        dir.path(),
        hub_vars(dir.path(), &upstream.uri(), true),
    )
    .await;
    let client = reqwest::Client::new();

    assert_eq!(
        create_alias(&client, &base, "x", "unknown/model")
            .await
            .status(),
        400
    );
    assert_eq!(
        create_alias(&client, &base, "bad/name", "up/m")
            .await
            .status(),
        400
    );
    assert_eq!(
        create_alias(&client, &base, "opus", "up/m").await.status(),
        200
    );
    assert_eq!(
        create_alias(&client, &base, "opus", "up/m").await.status(),
        409
    );
    let updated = client
        .put(format!("{base}/api/aliases/missing"))
        .json(&json!({"target": "up/m"}))
        .send()
        .await
        .unwrap();
    assert_eq!(updated.status(), 404);
    let deleted = client
        .delete(format!("{base}/api/aliases/missing"))
        .send()
        .await
        .unwrap();
    assert_eq!(deleted.status(), 404);
}

#[tokio::test]
async fn aliases_need_persistence() {
    let dir = tempfile::tempdir().unwrap();
    let (_hub, base) = start_hub_with_dir(
        dir.path(),
        HashMap::from([("LLM_HUB_PERSISTENT".to_owned(), "false".to_owned())]),
    )
    .await;
    let client = reqwest::Client::new();

    let created = create_alias(&client, &base, "opus", "up/m").await;
    assert_eq!(created.status(), 400);
    let listed: Value = client
        .get(format!("{base}/api/aliases"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();

    assert_eq!(listed, json!({"persistent": false, "aliases": []}));
}

#[tokio::test]
async fn an_alias_survives_a_restart() {
    let upstream = upstream().await;
    let dir = tempfile::tempdir().unwrap();
    let vars = hub_vars(dir.path(), &upstream.uri(), true);
    let client = reqwest::Client::new();

    let (hub, first_base) = start_hub_with_dir(dir.path(), vars.clone()).await;
    assert_eq!(
        create_alias(&client, &first_base, "opus", "up/m")
            .await
            .status(),
        200
    );
    drop(hub);
    wait_stopped(&client, &first_base).await;

    let (_hub, base) = start_hub_with_dir(dir.path(), vars).await;

    let listed: Value = client
        .get(format!("{base}/api/aliases"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(listed["aliases"][0]["name"], "opus");
    assert_eq!(listed["aliases"][0]["target"], "up/m");
    assert_eq!(chat_by_alias(&client, &base, "opus").await.status(), 200);
}
