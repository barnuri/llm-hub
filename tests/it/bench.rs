use tokio::process::Command;

use axum::routing::{get, post};
use axum::{Json, Router};
use serde_json::json;
use tokio::net::TcpListener;

async fn stub_hub(models: serde_json::Value) -> (String, tokio::task::JoinHandle<()>) {
    let app = Router::new()
        .route("/healthz", get(|| async { "ok" }))
        .route(
            "/v1/chat/completions",
            post(|| async {
                Json(json!({
                    "choices": [{"message": {"content": "OK"}}]
                }))
            }),
        )
        .route(
            "/v1/models",
            get(move || {
                let models = models.clone();
                async move { Json(models) }
            }),
        );
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let task = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    (format!("http://{address}"), task)
}

fn command(base: &str) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_llm-hub"));
    command
        .env("LLM_HUB_URL", base)
        .env("LLM_HUB_API_KEY", "test-key")
        // No harness is on the path, so the run skips it instead of starting a real agent.
        .env("PATH", "");
    command
}

#[tokio::test]
async fn cli_writes_reports_for_an_available_local_model() {
    let (base, task) = stub_hub(json!({"data": [{"id": "local/m"}]})).await;
    let dir = tempfile::tempdir().unwrap();
    let keep_list = dir.path().join("keep-list.txt");
    let out_dir = dir.path().join("out");
    std::fs::write(&keep_list, "local/m\n").unwrap();

    let output = command(&base)
        .args([
            "local",
            "bench",
            "--keep-list",
            keep_list.to_str().unwrap(),
            "--suite",
            "harness",
            "--harness",
            "codex",
            "--out",
            out_dir.to_str().unwrap(),
        ])
        .output()
        .await
        .unwrap();

    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let results: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(out_dir.join("results.json")).unwrap())
            .unwrap();
    assert_eq!(results[0]["model"], "local/m");
    assert_eq!(results[0]["suite"], "harness");
    assert!(out_dir.join("report.md").exists());
    task.abort();
}

#[tokio::test]
async fn cli_refuses_models_missing_from_the_local_catalog() {
    let (base, task) = stub_hub(json!({"data": [{"id": "remote/m"}]})).await;
    let dir = tempfile::tempdir().unwrap();
    let keep_list = dir.path().join("keep-list.txt");
    std::fs::write(&keep_list, "local/m\n").unwrap();

    let output = command(&base)
        .args([
            "local",
            "bench",
            "--keep-list",
            keep_list.to_str().unwrap(),
            "--suite",
            "checks",
        ])
        .output()
        .await
        .unwrap();

    assert!(!output.status.success());
    assert!(
        String::from_utf8_lossy(&output.stderr).contains("model is not a local hub row: local/m")
    );
    task.abort();
}

#[tokio::test]
async fn cli_reports_argument_errors() {
    let output = Command::new(env!("CARGO_BIN_EXE_llm-hub"))
        .args(["local", "bench", "--suite", "unknown"])
        .output()
        .await
        .unwrap();

    assert!(!output.status.success());
    assert!(String::from_utf8_lossy(&output.stderr).contains("unknown suite: unknown"));
}
