//! Integration tests for `mistralrs` rows of the local serving pool.
//!
//! An unsupported flag names the flag, and the gate refuses a row and has two overrides. No
//! test starts a real mistral.rs server: the binary is a path that does not exist.
#![cfg(unix)]
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    reason = "Integration tests fail by panicking"
)]

use crate::hub;

use std::collections::HashMap;
use std::path::Path;
use std::time::Duration;

use hub::{HubProcess, start_process_hub};

/// The gate refusal prefix, as `command.rs` builds it.
const REFUSED: &str = "the mistralrs engine refuses to start";

/// Owns one test's registry, model directory and hub. Dropping it stops the hub.
struct Fixture {
    _dir: tempfile::TempDir,
    _models: Option<tempfile::TempDir>,
    _hub: HubProcess,
    base: String,
}

impl Fixture {
    /// Starts a hub whose `local` profile serves `row` (the registry line, `|`-separated) from
    /// `models_dir`, or from an empty fixture directory with a fake `m.gguf`. `extra` sets vars.
    async fn start(row: &str, models_dir: Option<&Path>, extra: &[(&str, &str)]) -> Fixture {
        let dir = tempfile::tempdir().unwrap();
        let models = models_dir.map_or_else(
            || {
                let path = dir.path().join("models");
                std::fs::create_dir_all(&path).unwrap();
                std::fs::write(path.join("m.gguf"), "not a model").unwrap();
                path
            },
            Path::to_path_buf,
        );
        std::fs::write(
            dir.path().join("registry.txt"),
            format!("# id|repo|file|size_gb|ctx|quant|extra_flags|bin|engine\n{row}\n"),
        )
        .unwrap();
        let mut vars = HashMap::from([
            ("LLM_HUB_PROFILES".to_owned(), "local".to_owned()),
            ("LLM_HUB_LOCAL_KIND".to_owned(), "local".to_owned()),
            (
                "LLM_HUB_LOCAL_REGISTRY".to_owned(),
                path_str(&dir.path().join("registry.txt")),
            ),
            ("LLM_HUB_LOCAL_MODELS_DIR".to_owned(), path_str(&models)),
            (
                "LLM_HUB_LOCAL_HF_CACHE".to_owned(),
                path_str(&dir.path().join("hf")),
            ),
            (
                "LLM_HUB_LOCAL_GATE_FILE".to_owned(),
                path_str(&dir.path().join("gates.jsonl")),
            ),
            (
                "LLM_HUB_LOCAL_MISTRALRS_BIN".to_owned(),
                "/nonexistent/mistralrs".to_owned(),
            ),
            (
                "LLM_HUB_LOCAL_START_TIMEOUT_SECS".to_owned(),
                "20".to_owned(),
            ),
        ]);
        for (key, value) in extra {
            vars.insert((*key).to_owned(), (*value).to_owned());
        }
        let (hub, base) = start_process_hub(vars).await;
        Fixture {
            _dir: dir,
            _models: None,
            _hub: hub,
            base,
        }
    }

    /// Sends one chat request for `local/m` and returns the status and the body text.
    async fn chat(&self, body: serde_json::Value) -> (reqwest::StatusCode, String) {
        let client = reqwest::Client::builder()
            .timeout(Duration::from_mins(3))
            .build()
            .unwrap();
        let response = client
            .post(format!("{}/v1/chat/completions", self.base))
            .json(&body)
            .send()
            .await
            .unwrap();
        let status = response.status();
        (status, response.text().await.unwrap())
    }
}

fn path_str(path: &Path) -> String {
    path.to_string_lossy().into_owned()
}

fn chat_body(text: &str) -> serde_json::Value {
    serde_json::json!({
        "model": "local/m",
        "messages": [{"role": "user", "content": text}],
    })
}

/// A `mistralrs` registry row for id `m` with the given extra flags.
fn mistral_row(extra_flags: &str) -> String {
    format!("m|org/m|m.gguf|0.1|4096|Q4_K_M|{extra_flags}||mistralrs")
}

#[tokio::test]
async fn mistralrs_row_with_an_unsupported_flag_answers_that_flag() {
    let fixture = Fixture::start(&mistral_row("--spec-type ngram-cache"), None, &[]).await;
    let (status, body) = fixture.chat(chat_body("hi")).await;
    assert!(status.is_server_error(), "{status}: {body}");
    assert!(body.contains("--spec-type is not supported"), "{body}");
}

/// The gate runs before the external server starts.
mod gate {
    use super::*;

    #[tokio::test]
    async fn ungated_mistralrs_row_is_refused_without_an_override() {
        let fixture = Fixture::start(&mistral_row(""), None, &[]).await;
        let (status, body) = fixture.chat(chat_body("hi")).await;
        assert!(status.is_server_error(), "{status}: {body}");
        assert!(body.contains(REFUSED), "{body}");
    }

    #[tokio::test]
    async fn llama_pass_record_does_not_unlock_a_mistralrs_row() {
        let fixture_dir = tempfile::tempdir().unwrap();
        let model_path = fixture_dir.path().join("m.gguf");
        std::fs::write(&model_path, "not a model").unwrap();
        let meta = std::fs::metadata(&model_path).unwrap();
        let mtime = meta
            .modified()
            .unwrap()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs();
        let gate_file = fixture_dir.path().join("gates.jsonl");
        std::fs::write(
            &gate_file,
            serde_json::json!({
                "model": "m",
                "engine": "llama",
                "path": model_path,
                "size": meta.len(),
                "mtime": mtime,
                "verdict": "pass"
            })
            .to_string(),
        )
        .unwrap();
        let gate_file_value = path_str(&gate_file);
        let fixture = Fixture::start(
            &mistral_row(""),
            Some(fixture_dir.path()),
            &[("LLM_HUB_LOCAL_GATE_FILE", &gate_file_value)],
        )
        .await;
        let (status, body) = fixture.chat(chat_body("hi")).await;
        assert!(status.is_server_error(), "{status}: {body}");
        assert!(body.contains(REFUSED), "{body}");
    }

    #[tokio::test]
    async fn ungated_models_override_lets_the_row_past_the_gate() {
        let fixture = Fixture::start(
            &mistral_row(""),
            None,
            &[("LLM_HUB_LOCAL_UNGATED_MODELS", "m")],
        )
        .await;
        let (_, body) = fixture.chat(chat_body("hi")).await;
        assert!(!body.contains(REFUSED), "{body}");
    }

    #[tokio::test]
    async fn allow_ungated_override_lets_the_row_past_the_gate() {
        let fixture = Fixture::start(
            &mistral_row(""),
            None,
            &[("LLM_HUB_LOCAL_ALLOW_UNGATED", "true")],
        )
        .await;
        let (_, body) = fixture.chat(chat_body("hi")).await;
        assert!(!body.contains(REFUSED), "{body}");
    }
}
