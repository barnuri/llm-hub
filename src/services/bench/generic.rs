use std::time::Instant;

use serde::Deserialize;
use serde_json::{Value, json};

use super::retry::{self, RequestFailure};
use super::{BenchRecord, BenchStatus, BenchSuite, limits::Limits};
use crate::services::launch::hub_endpoint::HubEndpoint;

const CSV_ARITHMETIC: &str = include_str!("generic_tasks/csv_arithmetic.json");
const DATE_REASONING: &str = include_str!("generic_tasks/date_reasoning.json");
const JSON_EXTRACTION: &str = include_str!("generic_tasks/json_extraction.json");
const CODE_FIX: &str = include_str!("generic_tasks/code_fix.json");

const TASK_SOURCES: [&str; 4] = [CSV_ARITHMETIC, DATE_REASONING, JSON_EXTRACTION, CODE_FIX];

#[derive(Debug, Deserialize)]
struct GenericTask {
    id: String,
    prompt: String,
    scorer: Scorer,
    expected: Value,
}

#[derive(Clone, Copy, Debug, Deserialize)]
#[serde(rename_all = "snake_case")]
enum Scorer {
    JsonExact,
    ExactOutput,
}

/// Runs the generic benchmark with explicit endpoint and limit settings.
///
/// # Errors
/// Returns an error when an embedded task is invalid or the HTTP client cannot be built.
pub async fn run(
    model: &str,
    endpoint: &HubEndpoint,
    limits: Limits,
) -> Result<Vec<BenchRecord>, String> {
    let tasks = tasks()?;
    let http = crate::services::http_client::builder()
        .build()
        .map_err(|error| format!("generic benchmark client failed: {error}"))?;
    let mut records = Vec::with_capacity(tasks.len());

    for task in &tasks {
        records.push(run_task(&http, endpoint, model, task, limits).await);
    }

    Ok(records)
}

fn tasks() -> Result<Vec<GenericTask>, String> {
    TASK_SOURCES
        .iter()
        .map(|source| {
            serde_json::from_str(source)
                .map_err(|error| format!("embedded generic task is invalid: {error}"))
        })
        .collect()
}

async fn run_task(
    http: &reqwest::Client,
    endpoint: &HubEndpoint,
    model: &str,
    task: &GenericTask,
    limits: Limits,
) -> BenchRecord {
    let start = Instant::now();
    let body = json!({
        "model": model,
        "messages": [{"role": "user", "content": task.prompt}],
        "stream": false,
        "temperature": 0
    });
    let outcome = match retry::send(
        || async {
            let response = http
                .post(format!("{}/chat/completions", endpoint.v1_url()))
                .bearer_auth(endpoint.api_key())
                .timeout(limits.request_timeout)
                .json(&body)
                .send()
                .await
                .map_err(|error| RequestFailure::from_reqwest(&error))?
                .error_for_status()
                .map_err(|error| RequestFailure::from_reqwest(&error))?;
            Ok(response)
        },
        limits.retry_backoff,
    )
    .await
    {
        Ok(response) => score_response(response, task.scorer, &task.expected).await,
        Err(error) if error.is_timeout() => (BenchStatus::Timeout, error.to_string()),
        Err(error) => (BenchStatus::Error, error.to_string()),
    };

    BenchRecord {
        schema: 1,
        model: model.to_owned(),
        suite: BenchSuite::Generic,
        case: task.id.clone(),
        status: outcome.0,
        metrics: json!({}),
        started_at: String::new(),
        wall_s: start.elapsed().as_secs_f64(),
        detail: outcome.1,
    }
}

async fn score_response(
    response: reqwest::Response,
    scorer: Scorer,
    expected: &Value,
) -> (BenchStatus, String) {
    if let Err(error) = response.error_for_status_ref() {
        return (
            BenchStatus::Error,
            format!("hub returned an error: {error}"),
        );
    }
    let body: Value = match response.json().await {
        Ok(body) => body,
        Err(error) => {
            return (
                BenchStatus::Error,
                format!("hub response was not valid JSON: {error}"),
            );
        }
    };
    let Some(content) = body
        .pointer("/choices/0/message/content")
        .and_then(Value::as_str)
    else {
        return (
            BenchStatus::Error,
            String::from("hub response is missing choices[0].message.content"),
        );
    };

    if score(scorer, expected, content) {
        (
            BenchStatus::Pass,
            String::from("output matched expected result"),
        )
    } else {
        (
            BenchStatus::Fail,
            String::from("output did not match expected result"),
        )
    }
}

fn score(scorer: Scorer, expected: &Value, content: &str) -> bool {
    let normalized = normalize_content(content);
    match scorer {
        Scorer::JsonExact => {
            serde_json::from_str::<Value>(&normalized).is_ok_and(|actual| actual == *expected)
        }
        Scorer::ExactOutput => expected
            .as_str()
            .is_some_and(|expected| normalized == expected),
    }
}

fn normalize_content(content: &str) -> String {
    let trimmed = content.trim();
    let Some(fenced) = trimmed
        .strip_prefix("```")
        .and_then(|body| body.strip_suffix("```"))
    else {
        return trimmed.to_owned();
    };
    let body = fenced.trim_start();
    body.strip_prefix("json")
        .or_else(|| body.strip_prefix("rust"))
        .unwrap_or(body)
        .trim()
        .to_owned()
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use serde_json::json;
    use wiremock::matchers::{body_json, header, method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    use super::*;
    use crate::services::bench::limits::Limits;

    fn endpoint(url: &str) -> HubEndpoint {
        HubEndpoint::from_lookup(|name| match name {
            "LLM_HUB_URL" => Some(url.to_owned()),
            "LLM_HUB_API_KEY" => Some("key-1".to_owned()),
            _ => None,
        })
    }

    #[test]
    fn embedded_tasks_are_valid_and_unique() {
        let tasks = tasks().unwrap();
        let ids: std::collections::HashSet<&str> =
            tasks.iter().map(|task| task.id.as_str()).collect();

        assert_eq!(tasks.len(), 4);
        assert_eq!(ids.len(), tasks.len());
        assert!(tasks.iter().all(|task| !task.prompt.is_empty()));
    }

    #[test]
    fn json_scorer_accepts_exact_objects() {
        assert!(score(
            Scorer::JsonExact,
            &json!({"total": 21.25, "currency": "USD"}),
            "{\"currency\":\"USD\",\"total\":21.25}"
        ));
    }

    #[test]
    fn json_scorer_accepts_fenced_json_and_rejects_extra_keys() {
        let expected = json!({"status": "failed", "retryable": true});

        assert!(score(
            Scorer::JsonExact,
            &expected,
            "```json\n{\"status\":\"failed\",\"retryable\":true}\n```"
        ));
        assert!(!score(
            Scorer::JsonExact,
            &expected,
            "{\"status\":\"failed\",\"retryable\":true,\"extra\":1}"
        ));
    }

    #[test]
    fn json_scorer_rejects_non_json_output() {
        assert!(!score(
            Scorer::JsonExact,
            &json!({"answer": 2}),
            "the answer is 2"
        ));
    }

    #[test]
    fn exact_output_scorer_accepts_whitespace_and_a_fence() {
        let expected = json!("fn answer() -> i64 { 42 }");

        assert!(score(
            Scorer::ExactOutput,
            &expected,
            "  fn answer() -> i64 { 42 }\n"
        ));
        assert!(score(
            Scorer::ExactOutput,
            &expected,
            "```rust\nfn answer() -> i64 { 42 }\n```"
        ));
    }

    #[test]
    fn exact_output_scorer_rejects_different_code() {
        assert!(!score(
            Scorer::ExactOutput,
            &json!("fn answer() -> i64 { 42 }"),
            "fn answer() -> i64 { 43 }"
        ));
        assert!(!score(Scorer::ExactOutput, &json!(7), "7"));
    }

    #[tokio::test]
    async fn run_scores_all_tasks_through_the_hub() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/v1/chat/completions"))
            .and(header("authorization", "Bearer key-1"))
            .and(body_json(json!({
                "model": "local/m",
                "messages": [{"role": "user", "content": tasks().unwrap()[0].prompt}],
                "stream": false,
                "temperature": 0
            })))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "choices": [{"message": {"content": "{\"total\":21.25,\"currency\":\"USD\"}"}}]
            })))
            .mount(&server)
            .await;
        for task in tasks().unwrap().iter().skip(1) {
            let answer = match task.scorer {
                Scorer::JsonExact => task.expected.to_string(),
                Scorer::ExactOutput => task.expected.as_str().unwrap().to_owned(),
            };
            Mock::given(body_json(json!({
                "model": "local/m",
                "messages": [{"role": "user", "content": task.prompt}],
                "stream": false,
                "temperature": 0
            })))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "choices": [{"message": {"content": answer}}]
            })))
            .mount(&server)
            .await;
        }

        let records = run("local/m", &endpoint(&server.uri()), Limits::default())
            .await
            .unwrap();

        assert_eq!(records.len(), 4);
        assert!(
            records
                .iter()
                .all(|record| record.status == BenchStatus::Pass)
        );
        assert!(records.iter().all(|record| record.model == "local/m"));
    }

    #[tokio::test]
    async fn run_reports_http_errors() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .respond_with(ResponseTemplate::new(503))
            .mount(&server)
            .await;

        let records = run(
            "local/m",
            &endpoint(&server.uri()),
            Limits {
                retry_backoff: Duration::ZERO,
                ..Limits::default()
            },
        )
        .await
        .unwrap();

        assert!(
            records
                .iter()
                .all(|record| record.status == BenchStatus::Error)
        );
    }

    #[tokio::test]
    async fn service_unavailable_requests_are_retried() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .respond_with(ResponseTemplate::new(503))
            .up_to_n_times(1)
            .mount(&server)
            .await;
        let tasks = tasks().unwrap();
        for task in &tasks {
            let answer = match task.scorer {
                Scorer::JsonExact => task.expected.to_string(),
                Scorer::ExactOutput => task.expected.as_str().unwrap().to_owned(),
            };
            Mock::given(body_json(json!({
                "model": "local/m",
                "messages": [{"role": "user", "content": task.prompt}],
                "stream": false,
                "temperature": 0
            })))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "choices": [{"message": {"content": answer}}]
            })))
            .mount(&server)
            .await;
        }

        let records = run("local/m", &endpoint(&server.uri()), Limits::default())
            .await
            .unwrap();

        assert!(
            records
                .iter()
                .all(|record| record.status == BenchStatus::Pass)
        );
    }

    #[tokio::test]
    async fn run_reports_malformed_responses_as_errors() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({"choices": []})))
            .mount(&server)
            .await;

        let records = run("local/m", &endpoint(&server.uri()), Limits::default())
            .await
            .unwrap();

        assert!(
            records
                .iter()
                .all(|record| record.status == BenchStatus::Error)
        );
        assert!(
            records
                .iter()
                .all(|record| record.detail.contains("missing choices"))
        );
    }

    #[tokio::test]
    async fn run_reports_request_timeouts() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .respond_with(ResponseTemplate::new(200).set_delay(Duration::from_millis(30)))
            .mount(&server)
            .await;
        let limits = Limits {
            request_timeout: Duration::from_millis(1),
            retry_backoff: Duration::ZERO,
            ..Limits::default()
        };

        let records = run("local/m", &endpoint(&server.uri()), limits)
            .await
            .unwrap();

        assert!(
            records
                .iter()
                .all(|record| record.status == BenchStatus::Timeout)
        );
    }
}
