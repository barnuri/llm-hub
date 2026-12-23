//! Worker outcome report (`/api/outcomes`) APM span through the real hub binary and a loopback collector.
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

const TRACE: &str = "4bf92f3577b34da6a3ce929d0e0e4736";
const PARENT: &str = "00f067aa0ba902b7";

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

/// Waits on collector receipts until `want` holds over the spans and metric points. A batch posts
/// its traces first and its metrics second, so the caller waits for both.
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

#[tokio::test]
async fn worker_outcome_report_exports_one_child_hub_span() {
    let (endpoint, collected) = collector().await;
    let seen = Arc::clone(&collected.seen);
    let vars = HashMap::from([
        ("OTEL_EXPORTER_OTLP_ENDPOINT".to_owned(), endpoint),
        ("LLM_HUB_APM_FLUSH_MS".to_owned(), "50".to_owned()),
    ]);
    let (_hub, base) = start_hub(vars).await;
    let body = json!({"task_id": "task-1", "model": "local/m", "outcome": "pass"});
    let first: Value = reqwest::Client::new()
        .post(format!("{base}/api/outcomes"))
        .header("traceparent", format!("00-{TRACE}-{PARENT}-01"))
        .json(&body)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    // Accounting is unchanged: the response keeps its shape and counts.
    assert_eq!(first["passed"], 1, "{first}");
    assert_eq!(first["failed"], 0);
    assert_eq!(first["task_id"], "task-1");
    // The metrics post follows the traces post of the same batch, so any duplicate span is in it.
    wait_for(&collected, |s, metric_points| {
        !s.is_empty() && metric_points >= s.len()
    })
    .await;
    let all = spans(&seen);
    let all: Vec<_> = all
        .iter()
        .filter(|s| s["name"] == "hub.outcome.write")
        .collect();
    assert_eq!(all.len(), 1, "{all:#?}");
    assert_eq!(all[0]["traceId"], TRACE);
    assert_eq!(all[0]["parentSpanId"], PARENT);
    let text = serde_json::to_string(&spans(&seen)).unwrap();
    assert!(
        !text.contains("task-1") && !text.contains("local/m"),
        "{text}"
    );
}
