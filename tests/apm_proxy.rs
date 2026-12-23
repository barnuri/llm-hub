//! APM export through the real hub binary: a loopback collector and loopback fake upstreams, no network.
//! Each test runs its own in-process hub, so its exporter state is independent of every other test.
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    reason = "Integration tests fail by panicking"
)]

#[path = "support/hub.rs"]
mod hub;

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde_json::{Value, json};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

const TRACE: &str = "4bf92f3577b34da6a3ce929d0e0e4736";
const PARENT: &str = "00f067aa0ba902b7";
const SECRET_PROMPT: &str = "secret-prompt-zebra";

type Seen = Arc<Mutex<Vec<(String, Value)>>>;

/// What the collector received, and a signal that fires on every receipt.
struct Collector {
    seen: Seen,
    receipt: Arc<tokio::sync::Notify>,
}

/// A collector that records every POST body by path and answers 200.
async fn collector() -> (String, Collector) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let seen: Seen = Arc::default();
    let store = Arc::clone(&seen);
    let receipt = Arc::new(tokio::sync::Notify::new());
    let signal = Arc::clone(&receipt);
    tokio::spawn(async move {
        loop {
            let Ok((mut sock, _)) = listener.accept().await else {
                return;
            };
            let store = Arc::clone(&store);
            let signal = Arc::clone(&signal);
            tokio::spawn(async move {
                let mut buf = Vec::new();
                let mut chunk = [0u8; 4096];
                loop {
                    let Ok(n) = sock.read(&mut chunk).await else {
                        return;
                    };
                    if n == 0 {
                        return;
                    }
                    buf.extend_from_slice(&chunk[..n]);
                    let text = String::from_utf8_lossy(&buf).into_owned();
                    let Some((head, body)) = text.split_once("\r\n\r\n") else {
                        continue;
                    };
                    let len = head
                        .lines()
                        .find_map(|l| {
                            l.to_ascii_lowercase()
                                .strip_prefix("content-length:")
                                .map(|v| v.trim().parse::<usize>().unwrap())
                        })
                        .unwrap_or(0);
                    if body.len() < len {
                        continue;
                    }
                    let path = head.split_whitespace().nth(1).unwrap_or("").to_owned();
                    if let Ok(json) = serde_json::from_str(body) {
                        store.lock().unwrap().push((path, json));
                        signal.notify_one();
                    }
                    let _ = sock
                        .write_all(
                            b"HTTP/1.1 200 OK\r\ncontent-length: 2\r\nconnection: close\r\n\r\n{}",
                        )
                        .await;
                    return;
                }
            });
        }
    });
    (base, Collector { seen, receipt })
}

fn spans(seen: &Seen) -> Vec<Value> {
    seen.lock()
        .unwrap()
        .iter()
        .filter(|(p, _)| p == "/v1/traces")
        .flat_map(|(_, b)| {
            b["resourceSpans"][0]["scopeSpans"][0]["spans"]
                .as_array()
                .cloned()
                .unwrap_or_default()
        })
        .collect()
}

/// Starts an in-process hub with its own store file, so no hub shares state with another.
async fn start_hub(vars: HashMap<String, String>) -> (hub::InProcessHub, String) {
    let dir = tempfile::tempdir().unwrap().keep();
    let mut all = HashMap::from([
        ("LLM_HUB_PERSISTENT".to_owned(), "true".to_owned()),
        ("LLM_HUB_STORE".to_owned(), "sqlite".to_owned()),
        (
            "LLM_HUB_STORE_PATH".to_owned(),
            dir.join("hub.db").display().to_string(),
        ),
    ]);
    all.extend(vars);
    hub::start_hub_with_dir(&dir, all).await
}

/// Metric data points received so far.
fn points(seen: &Seen) -> usize {
    seen.lock()
        .unwrap()
        .iter()
        .filter(|(p, _)| p == "/v1/metrics")
        .map(|(_, b)| {
            b["resourceMetrics"][0]["scopeMetrics"][0]["metrics"][0]["histogram"]["dataPoints"]
                .as_array()
                .unwrap()
                .len()
        })
        .sum()
}

/// Waits on collector receipts until `want` holds over the spans. A batch posts its traces first
/// and its metrics second, so the caller's predicate can wait for both.
async fn wait_for(collector: &Collector, want: impl Fn(&[Value], usize) -> bool) -> Vec<Value> {
    let end = Instant::now() + Duration::from_secs(8);
    loop {
        let all = spans(&collector.seen);
        if want(&all, points(&collector.seen)) {
            return all;
        }
        let left = end.saturating_duration_since(Instant::now());
        assert!(
            !left.is_zero(),
            "collector never received the export: {all:#?}"
        );
        let _ = tokio::time::timeout(left, collector.receipt.notified()).await;
    }
}

fn named<'a>(all: &'a [Value], name: &str) -> Vec<&'a Value> {
    all.iter().filter(|s| s["name"] == name).collect()
}

fn attr(span: &Value, key: &str) -> Option<String> {
    span["attributes"]
        .as_array()?
        .iter()
        .find(|a| a["key"] == key)
        .map(|a| a["value"]["stringValue"].as_str().unwrap_or("").to_owned())
}

fn ok_json() -> ResponseTemplate {
    ResponseTemplate::new(200).set_body_json(json!({
        "id": "c1", "object": "chat.completion",
        "choices": [{"index": 0, "message": {"role": "assistant", "content": "ok"}, "finish_reason": "stop"}],
        "usage": {"prompt_tokens": 7, "completion_tokens": 3, "total_tokens": 10}
    }))
}

fn hub_vars(limited: &MockServer, healthy: &MockServer, endpoint: &str) -> HashMap<String, String> {
    HashMap::from([
        ("LLM_HUB_PROFILES".into(), "limited,healthy".into()),
        ("LLM_HUB_LIMITED_BASE_URL".into(), limited.uri()),
        ("LLM_HUB_HEALTHY_BASE_URL".into(), healthy.uri()),
        ("OTEL_EXPORTER_OTLP_ENDPOINT".into(), endpoint.into()),
        ("LLM_HUB_APM_FLUSH_MS".into(), "50".into()),
    ])
}

#[tokio::test]
#[allow(clippy::too_many_lines, reason = "one scenario reads top to bottom")]
async fn proxy_and_outcome_routes_export_linked_private_spans() {
    let limited = MockServer::start().await;
    let healthy = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/chat/completions"))
        .respond_with(
            ResponseTemplate::new(429).set_body_string("quota exceeded for sk-secret-key"),
        )
        .mount(&limited)
        .await;
    let sse = "data: {\"id\":\"c\",\"choices\":[{\"index\":0,\"delta\":{\"content\":\"hi\"}}]}\n\n\
        data: {\"id\":\"c\",\"choices\":[],\"usage\":{\"prompt_tokens\":5,\"completion_tokens\":2,\"total_tokens\":7}}\n\n\
        data: [DONE]\n\n";
    Mock::given(method("POST"))
        .and(path("/chat/completions"))
        .respond_with(move |req: &wiremock::Request| {
            if String::from_utf8_lossy(&req.body).contains("\"stream\":true") {
                ResponseTemplate::new(200)
                    .insert_header("content-type", "text/event-stream")
                    .set_body_string(sse)
            } else {
                ok_json()
            }
        })
        .mount(&healthy)
        .await;
    let (endpoint, collected) = collector().await;
    let seen = Arc::clone(&collected.seen);
    let (_hub, base) = start_hub(hub_vars(&limited, &healthy, &endpoint)).await;
    let client = reqwest::Client::new();
    let traceparent = format!("00-{TRACE}-{PARENT}-01");

    // 1. 429 on the first model, then success on the fallback.
    let response = client
        .post(format!("{base}/v1/chat/completions"))
        .header("traceparent", &traceparent)
        .header("x-llm-hub-fallbacks", "healthy/gpt-fallback")
        .json(&json!({"model": "limited/gpt-main", "messages": [{"role": "user", "content": SECRET_PROMPT}]}))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
    let body: Value = response.json().await.unwrap();
    assert_eq!(
        body["usage"]["total_tokens"], 10,
        "token accounting untouched"
    );

    // 2. A stream that ends once.
    let streamed = client
        .post(format!("{base}/v1/chat/completions"))
        .header("traceparent", &traceparent)
        .json(&json!({"model": "healthy/gpt-fallback", "stream": true, "stream_options": {"include_usage": true},
            "messages": [{"role": "user", "content": SECRET_PROMPT}]}))
        .send()
        .await
        .unwrap()
        .text()
        .await
        .unwrap();
    assert!(streamed.contains("[DONE]"));

    // 3. Worker outcome report.
    let reported = client
        .post(format!("{base}/api/smart-auto/outcome"))
        .header("traceparent", &traceparent)
        .json(&json!({"attempt": "attempt-1", "code": "tests_passed"}))
        .send()
        .await
        .unwrap();
    assert_eq!(reported.status(), 200, "{:?}", reported.text().await);

    let all = wait_for(&collected, |s, metric_points| {
        named(s, "hub.provider.call").len() >= 3
            && named(s, "hub.outcome.write").len() == 1
            && named(s, "hub.proxy.route").len() >= 2
            && metric_points >= s.len()
    })
    .await;
    let routes = named(&all, "hub.proxy.route");
    let providers = named(&all, "hub.provider.call");
    let outcomes = named(&all, "hub.outcome.write");
    assert_eq!(routes.len(), 2, "{all:#?}");
    assert_eq!(
        providers.len(),
        3,
        "429, fallback success, stream: {all:#?}"
    );
    assert_eq!(outcomes.len(), 1);
    for span in &all {
        assert_eq!(span["traceId"], TRACE);
        assert_ne!(span["spanId"], PARENT, "fresh child id");
        assert_eq!(span["spanId"].as_str().unwrap().len(), 16);
    }
    for route in &routes {
        assert_eq!(route["parentSpanId"], PARENT);
    }
    assert_eq!(outcomes[0]["parentSpanId"], PARENT);
    // Provider spans hang off a route span; the 429 attempt is kept and tagged quota.
    let route_ids: Vec<&Value> = routes.iter().map(|r| &r["spanId"]).collect();
    assert!(
        providers
            .iter()
            .all(|p| route_ids.contains(&&p["parentSpanId"]))
    );
    let outcome_counts = |o: &str| {
        providers
            .iter()
            .filter(|p| attr(p, "outcome").as_deref() == Some(o))
            .count()
    };
    assert_eq!(outcome_counts("quota"), 1, "discarded 429: {providers:#?}");
    assert_eq!(outcome_counts("ok"), 2);
    // Exactly one terminal outcome for the stream: the second route owns one provider span.
    let stream_route = routes
        .iter()
        .find(|r| {
            providers
                .iter()
                .filter(|p| p["parentSpanId"] == r["spanId"])
                .count()
                == 1
        })
        .unwrap();
    assert_eq!(
        providers
            .iter()
            .filter(|p| p["parentSpanId"] == stream_route["spanId"])
            .count(),
        1
    );
    // One delta histogram point per operation.
    let points = points(&seen);
    assert_eq!(points, all.len());

    // Privacy: nothing the user or provider said, no URLs, no headers.
    let exported = serde_json::to_string(&*seen.lock().unwrap()).unwrap();
    for banned in [
        SECRET_PROMPT,
        "sk-secret-key",
        "quota exceeded",
        "127.0.0.1",
        "http://",
        "traceparent",
        "attempt-1",
    ] {
        assert!(!exported.contains(banned), "export leaks {banned}");
    }
    // Upstreams never see telemetry headers.
    for server in [&limited, &healthy] {
        for request in server.received_requests().await.unwrap() {
            for name in ["traceparent", "tracestate", "baggage"] {
                assert!(!request.headers.contains_key(name), "upstream got {name}");
            }
        }
    }
}

#[tokio::test]
async fn collector_down_does_not_affect_requests() {
    let limited = MockServer::start().await;
    let healthy = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/chat/completions"))
        .respond_with(ok_json())
        .mount(&healthy)
        .await;
    let dead = {
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        format!("http://{}", l.local_addr().unwrap())
    };
    let (_hub, base) = start_hub(hub_vars(&limited, &healthy, &dead)).await;
    let response = reqwest::Client::new()
        .post(format!("{base}/v1/chat/completions"))
        .json(&json!({"model": "healthy/gpt-fallback", "messages": [{"role": "user", "content": "hi"}]}))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
    let body: Value = response.json().await.unwrap();
    assert_eq!(body["usage"]["total_tokens"], 10);
}
