//! Quota routing on the real request path: a test limit and header windows reach `free/auto`.

use std::collections::HashMap;

use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, Request, ResponseTemplate};

use crate::hub::start_hub;

async fn upstream(models: &[&str], extra_headers: &[(&str, &str)]) -> MockServer {
    let server = MockServer::start().await;
    let list: Vec<_> = models
        .iter()
        .map(|id| serde_json::json!({"id": id, "object": "model"}))
        .collect();
    Mock::given(method("GET"))
        .and(path("/models"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_json(serde_json::json!({"object": "list", "data": list})),
        )
        .mount(&server)
        .await;
    let headers: Vec<(String, String)> = extra_headers
        .iter()
        .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
        .collect();
    Mock::given(method("POST"))
        .and(path("/chat/completions"))
        .respond_with(move |req: &Request| {
            let body: serde_json::Value = serde_json::from_slice(&req.body).unwrap();
            let mut reply = ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "id": "c", "object": "chat.completion", "model": body["model"],
                "choices": [{"index": 0, "message": {"role": "assistant", "content": "ok"}, "finish_reason": "stop"}],
                "usage": {"prompt_tokens": 1, "completion_tokens": 1, "total_tokens": 2}
            }));
            for (k, v) in &headers {
                reply = reply.insert_header(k.as_str(), v.as_str());
            }
            reply
        })
        .mount(&server)
        .await;
    server
}

async fn serve_one(client: &reqwest::Client, base: &str) -> (u16, String) {
    let response = client
        .post(format!("{base}/v1/chat/completions"))
        .json(&serde_json::json!({"model": "free/auto", "messages": [{"role": "user", "content": "hi"}]}))
        .send()
        .await
        .unwrap();
    let status = response.status().as_u16();
    let body: serde_json::Value = response.json().await.unwrap_or_default();
    (
        status,
        body["model"].as_str().unwrap_or_default().to_owned(),
    )
}

/// The hub fills its model list in the background after start. A request before that answers 503.
async fn wait_for_models(client: &reqwest::Client, base: &str) {
    for _ in 0..500 {
        let models: serde_json::Value = client
            .get(format!("{base}/v1/models"))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        if models["data"]
            .as_array()
            .is_some_and(|list| list.iter().any(|model| model["owned_by"] != "hub"))
        {
            return;
        }
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    panic!("the hub listed no model within 5 s");
}

async fn status(client: &reqwest::Client, base: &str) -> serde_json::Value {
    client
        .get(format!("{base}/api/free/status"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap()
}

async fn test_limit(client: &reqwest::Client, base: &str, provider: &str, model: &str) {
    let response = client
        .put(format!("{base}/api/free/quota/test-limit"))
        .json(&serde_json::json!({"provider": provider, "model": model, "per_minute": 1}))
        .send()
        .await
        .unwrap();
    assert!(response.status().is_success());
}

#[tokio::test]
async fn test_limits_walk_models_of_one_provider_then_the_next_provider() {
    let gemini = upstream(&["models/gemini-flash-a", "models/gemini-flash-b"], &[]).await;
    let groq = upstream(&["llama-3.3-70b"], &[]).await;
    let (_hub, base) = start_hub(HashMap::from([
        ("LLM_HUB_PROFILES".into(), "gemini,groq".into()),
        ("LLM_HUB_GEMINI_BASE_URL".into(), gemini.uri()),
        ("LLM_HUB_GEMINI_PROVIDER".into(), "gemini".into()),
        ("LLM_HUB_GEMINI_API_KEY".into(), "k1".into()),
        ("LLM_HUB_GEMINI_API_KEY_2".into(), "k2".into()),
        ("LLM_HUB_GEMINI_MODELS".into(), "*gemini-*".into()),
        ("LLM_HUB_GROQ_BASE_URL".into(), groq.uri()),
        ("LLM_HUB_GROQ_PROVIDER".into(), "groq".into()),
        ("LLM_HUB_GROQ_API_KEY".into(), "g1".into()),
    ]))
    .await;
    let client = reqwest::Client::new();
    wait_for_models(&client, &base).await;
    // Names with and without the `models/` prefix both cap the model, on every key.
    test_limit(&client, &base, "gemini", "gemini-flash-a").await;
    test_limit(&client, &base, "gemini", "models/gemini-flash-b").await;
    test_limit(&client, &base, "groq", "llama-3.3-70b").await;

    let mut served = Vec::new();
    for _ in 0..3 {
        let (code, model) = serve_one(&client, &base).await;
        assert_eq!(code, 200, "{model}");
        served.push(model);
    }
    let gemini_models: Vec<_> = served.iter().filter(|m| m.contains("gemini")).collect();
    assert_eq!(served[2], "llama-3.3-70b", "{served:?}");
    assert_eq!(gemini_models.len(), 2, "{served:?}");
    assert_ne!(served[0], served[1], "the same model twice: {served:?}");

    let (code, _) = serve_one(&client, &base).await;
    assert_eq!(code, 429, "every model used up");
}

#[tokio::test]
async fn one_request_adds_header_windows_to_the_status() {
    let groq = upstream(
        &["llama-3.3-70b"],
        &[
            ("x-ratelimit-limit-requests", "30"),
            ("x-ratelimit-remaining-requests", "29"),
            ("x-ratelimit-reset-requests", "2s"),
        ],
    )
    .await;
    let (_hub, base) = start_hub(HashMap::from([
        ("LLM_HUB_PROFILES".into(), "groq".into()),
        ("LLM_HUB_GROQ_BASE_URL".into(), groq.uri()),
        ("LLM_HUB_GROQ_PROVIDER".into(), "groq".into()),
        ("LLM_HUB_GROQ_API_KEY".into(), "g1".into()),
    ]))
    .await;
    let client = reqwest::Client::new();
    wait_for_models(&client, &base).await;
    assert!(
        status(&client, &base).await["quota"]
            .as_array()
            .unwrap()
            .is_empty()
    );
    assert_eq!(serve_one(&client, &base).await.0, 200);
    let rows = status(&client, &base).await["quota"].clone();
    let row = &rows.as_array().unwrap()[0];
    assert_eq!(row["profile"], "groq");
    assert_eq!(row["windows"][0]["limit"], 30, "{rows}");
}
