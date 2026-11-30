use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use futures_util::future::join_all;
use serde_json::{Value, json};

use super::limits::Limits;
use super::retry::{self, RequestFailure};
use super::{BenchRecord, BenchStatus, BenchSuite};
use crate::services::launch::hub_endpoint::HubEndpoint;

const TOOL_NAME: &str = "add_numbers";

/// Runs the tool-call and concurrency checks for one model.
pub async fn run(
    client: &reqwest::Client,
    endpoint: &HubEndpoint,
    model: &str,
    limits: Limits,
) -> Vec<BenchRecord> {
    vec![
        run_tool_call(
            client,
            endpoint,
            model,
            limits.request_timeout,
            limits.retry_backoff,
        )
        .await,
        run_concurrency(client, endpoint, model, limits).await,
    ]
}

async fn run_tool_call(
    client: &reqwest::Client,
    endpoint: &HubEndpoint,
    model: &str,
    timeout: Duration,
    retry_backoff: Duration,
) -> BenchRecord {
    let started_at = timestamp_now();
    let started = Instant::now();
    let body = json!({
        "model": model,
        "messages": [{"role": "user", "content": "Add 2 and 3. Use the tool."}],
        "tools": [{
            "type": "function",
            "function": {
                "name": TOOL_NAME,
                "description": "Add two integers.",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "left": {"type": "integer"},
                        "right": {"type": "integer"}
                    },
                    "required": ["left", "right"],
                    "additionalProperties": false
                }
            }
        }],
        "tool_choice": {"type": "function", "function": {"name": TOOL_NAME}}
    });

    match send_request(client, endpoint, body, timeout, retry_backoff).await {
        Ok(payload) => {
            tool_call_record(model, started_at, started.elapsed().as_secs_f64(), &payload)
        }
        Err(error) => error_record(model, "tool-call", started_at, started.elapsed(), &error),
    }
}

async fn run_concurrency(
    client: &reqwest::Client,
    endpoint: &HubEndpoint,
    model: &str,
    limits: Limits,
) -> BenchRecord {
    let started_at = timestamp_now();
    let started = Instant::now();
    let requests = (0..limits.concurrency).map(|index| {
        send_request(
            client,
            endpoint,
            json!({
                "model": model,
                "messages": [{
                    "role": "user",
                    "content": format!("Reply with the single integer {index}.")
                }],
                "max_tokens": 4
            }),
            limits.request_timeout,
            limits.retry_backoff,
        )
    });
    let outcomes = join_all(requests).await;
    let wall_s = started.elapsed().as_secs_f64();
    let success_count = outcomes.iter().filter(|outcome| outcome.is_ok()).count();
    let detail = if success_count == limits.concurrency {
        String::new()
    } else {
        format!(
            "{success_count} of {} concurrent requests succeeded",
            limits.concurrency
        )
    };

    BenchRecord {
        schema: 1,
        model: model.to_owned(),
        suite: BenchSuite::Checks,
        case: "concurrency".to_owned(),
        status: if success_count == limits.concurrency {
            BenchStatus::Pass
        } else {
            BenchStatus::Fail
        },
        metrics: json!({
            "requested": limits.concurrency,
            "succeeded": success_count,
            "wall_s": wall_s
        }),
        started_at,
        wall_s,
        detail,
    }
}

async fn send_request(
    client: &reqwest::Client,
    endpoint: &HubEndpoint,
    body: Value,
    timeout: Duration,
    retry_backoff: Duration,
) -> Result<Value, RequestFailure> {
    retry::send(
        || async {
            let request = client
                .post(format!("{}/v1/chat/completions", endpoint.url()))
                .bearer_auth(endpoint.api_key())
                .json(&body)
                .send();
            let response = tokio::time::timeout(timeout, request)
                .await
                .map_err(|_| RequestFailure::Timeout)?
                .map_err(|error| RequestFailure::from_reqwest(&error))?
                .error_for_status()
                .map_err(|error| RequestFailure::from_reqwest(&error))?;

            response
                .json()
                .await
                .map_err(|error| RequestFailure::Body(error.to_string()))
        },
        retry_backoff,
    )
    .await
}

fn tool_call_record(model: &str, started_at: String, wall_s: f64, payload: &Value) -> BenchRecord {
    let tool_call = payload["choices"][0]["message"]["tool_calls"]
        .as_array()
        .and_then(|calls| calls.first());
    let valid = tool_call.is_some_and(|call| {
        call["type"] == "function"
            && call["function"]["name"] == TOOL_NAME
            && call["function"]["arguments"]
                .as_str()
                .and_then(|arguments| serde_json::from_str::<Value>(arguments).ok())
                .is_some_and(|arguments| valid_arguments(&arguments))
    });

    BenchRecord {
        schema: 1,
        model: model.to_owned(),
        suite: BenchSuite::Checks,
        case: "tool-call".to_owned(),
        status: if valid {
            BenchStatus::Pass
        } else {
            BenchStatus::Fail
        },
        metrics: json!({"valid_tool_call": valid}),
        started_at,
        wall_s,
        detail: if valid {
            String::new()
        } else {
            "response did not contain a valid tool call".to_owned()
        },
    }
}

fn valid_arguments(arguments: &Value) -> bool {
    arguments["left"] == 2 && arguments["right"] == 3
}

fn error_record(
    model: &str,
    case: &str,
    started_at: String,
    elapsed: Duration,
    error: &RequestFailure,
) -> BenchRecord {
    BenchRecord {
        schema: 1,
        model: model.to_owned(),
        suite: BenchSuite::Checks,
        case: case.to_owned(),
        status: if error.is_timeout() {
            BenchStatus::Timeout
        } else {
            BenchStatus::Error
        },
        metrics: json!({}),
        started_at,
        wall_s: elapsed.as_secs_f64(),
        detail: error.to_string(),
    }
}

fn timestamp_now() -> String {
    let seconds = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs();
    let days = seconds / 86_400;
    let day_seconds = seconds % 86_400;
    let (year, month, day) = civil_date(days);
    format!(
        "{year:04}-{month:02}-{day:02}T{:02}:{:02}:{:02}Z",
        day_seconds / 3_600,
        day_seconds / 60 % 60,
        day_seconds % 60
    )
}

fn civil_date(days_since_epoch: u64) -> (i64, u64, u64) {
    let days = i128::from(days_since_epoch) + 719_468;
    let era = days.div_euclid(146_097);
    let day_of_era = days - era * 146_097;
    let year_of_era =
        (day_of_era - day_of_era / 1_460 + day_of_era / 36_524 - day_of_era / 146_096) / 365;
    let year = i64::try_from(year_of_era + era * 400).unwrap_or_default();
    let day_of_year = day_of_era - (365 * year_of_era + year_of_era / 4 - year_of_era / 100);
    let shifted_month = (5 * day_of_year + 2) / 153;
    let day = u64::try_from(day_of_year - (153 * shifted_month + 2) / 5 + 1).unwrap_or(1);
    let month = u64::try_from(shifted_month + if shifted_month < 10 { 3 } else { -9 }).unwrap_or(1);
    let adjusted_year = year + i64::from(month <= 2);
    (adjusted_year, month, day)
}

#[cfg(test)]
mod tests {
    use std::net::SocketAddr;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::Duration;

    use axum::extract::State;
    use axum::http::HeaderMap;
    use axum::response::IntoResponse;
    use axum::routing::post;
    use axum::{Json, Router};
    use serde_json::{Value, json};
    use tokio::net::TcpListener;

    use super::{civil_date, run, tool_call_record};
    use crate::services::bench::limits::Limits;
    use crate::services::bench::{BenchStatus, BenchSuite};
    use crate::services::launch::hub_endpoint::HubEndpoint;

    #[derive(Clone)]
    struct StubState {
        requests: Arc<AtomicUsize>,
        delay: Duration,
        tool_call: bool,
        fail_every: Option<usize>,
        failure_status: axum::http::StatusCode,
    }

    impl Default for StubState {
        fn default() -> Self {
            Self {
                requests: Arc::new(AtomicUsize::new(0)),
                delay: Duration::ZERO,
                tool_call: false,
                fail_every: None,
                failure_status: axum::http::StatusCode::INTERNAL_SERVER_ERROR,
            }
        }
    }

    async fn completions(
        State(state): State<StubState>,
        headers: HeaderMap,
        Json(body): Json<Value>,
    ) -> impl IntoResponse {
        assert_eq!(headers["authorization"], "Bearer test-key");
        let request = state.requests.fetch_add(1, Ordering::SeqCst);
        if !state.delay.is_zero() {
            tokio::time::sleep(state.delay).await;
        }
        if state
            .fail_every
            .is_some_and(|every| (request + 1) % every == 0)
        {
            return state.failure_status.into_response();
        }
        if state.tool_call && body.get("tools").is_some() {
            return Json(json!({
                "choices": [{"message": {"tool_calls": [{
                    "type": "function",
                    "function": {"name": "add_numbers", "arguments": "{\"left\":2,\"right\":3}"}
                }]}}]
            }))
            .into_response();
        }
        Json(json!({"choices": [{"message": {"content": "ok"}}]})).into_response()
    }

    async fn stub(state: StubState) -> (String, tokio::task::JoinHandle<()>) {
        let app = Router::new()
            .route("/v1/chat/completions", post(completions))
            .with_state(state);
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address: SocketAddr = listener.local_addr().unwrap();
        let task = tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });
        (format!("http://{address}"), task)
    }

    fn endpoint(url: &str) -> HubEndpoint {
        HubEndpoint::from_lookup(|name| match name {
            "LLM_HUB_URL" => Some(url.to_owned()),
            "LLM_HUB_API_KEY" => Some("test-key".to_owned()),
            _ => None,
        })
    }

    fn limits() -> Limits {
        Limits {
            request_timeout: Duration::from_secs(1),
            harness_timeout: Duration::from_secs(1),
            concurrency: 4,
            retry_backoff: Duration::ZERO,
        }
    }

    #[test]
    fn civil_date_uses_the_unix_epoch() {
        assert_eq!(civil_date(0), (1970, 1, 1));
        assert_eq!(civil_date(20_448), (2025, 12, 26));
    }

    #[test]
    fn valid_tool_call_passes() {
        let payload = json!({
            "choices": [{"message": {"tool_calls": [{
                "type": "function",
                "function": {"name": "add_numbers", "arguments": "{\"left\":2,\"right\":3}"}
            }]}}]
        });

        let record = tool_call_record("local/m", String::new(), 0.1, &payload);

        assert_eq!(record.status, BenchStatus::Pass);
        assert_eq!(record.metrics["valid_tool_call"], true);
    }

    #[test]
    fn malformed_tool_call_fails() {
        let payload = json!({
            "choices": [{"message": {"tool_calls": [{
                "type": "function",
                "function": {"name": "add_numbers", "arguments": "not-json"}
            }]}}]
        });

        let record = tool_call_record("local/m", String::new(), 0.1, &payload);

        assert_eq!(record.status, BenchStatus::Fail);
        assert!(!record.detail.is_empty());
    }

    #[tokio::test]
    async fn all_requests_succeed_both_checks_pass() {
        let state = StubState {
            tool_call: true,
            ..StubState::default()
        };
        let (url, task) = stub(state.clone()).await;

        let records = run(
            &reqwest::Client::new(),
            &endpoint(&url),
            "local/m",
            limits(),
        )
        .await;
        task.abort();

        assert_eq!(records.len(), 2);
        assert!(
            records
                .iter()
                .all(|record| record.status == BenchStatus::Pass)
        );
        assert_eq!(records[0].case, "tool-call");
        assert_eq!(records[1].case, "concurrency");
        assert_eq!(records[1].metrics["requested"], 4);
        assert_eq!(records[1].metrics["succeeded"], 4);
        assert_eq!(state.requests.load(Ordering::SeqCst), 5);
    }

    #[tokio::test]
    async fn one_concurrent_request_fails_concurrency_fails() {
        let state = StubState {
            tool_call: true,
            fail_every: Some(3),
            failure_status: axum::http::StatusCode::INTERNAL_SERVER_ERROR,
            ..StubState::default()
        };
        let (url, task) = stub(state).await;

        let records = run(
            &reqwest::Client::new(),
            &endpoint(&url),
            "local/m",
            limits(),
        )
        .await;
        task.abort();

        assert_eq!(records[0].status, BenchStatus::Pass);
        assert_eq!(records[1].status, BenchStatus::Fail);
        assert_eq!(records[1].metrics["succeeded"], 3);
    }

    #[tokio::test]
    async fn request_exceeds_limit_returns_timeout() {
        let state = StubState {
            delay: Duration::from_millis(100),
            ..StubState::default()
        };
        let (url, task) = stub(state).await;
        let test_limits = Limits {
            request_timeout: Duration::from_millis(5),
            harness_timeout: Duration::from_secs(1),
            concurrency: 1,
            retry_backoff: Duration::ZERO,
        };

        let records = run(
            &reqwest::Client::new(),
            &endpoint(&url),
            "local/m",
            test_limits,
        )
        .await;
        task.abort();

        assert_eq!(records[0].status, BenchStatus::Timeout);
        assert_eq!(records[1].status, BenchStatus::Fail);
        assert_eq!(records[1].metrics["succeeded"], 0);
        assert!(
            records
                .iter()
                .all(|record| record.suite == BenchSuite::Checks)
        );
    }

    #[tokio::test]
    async fn endpoint_unreachable_does_not_pass() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        drop(listener);
        let endpoint = endpoint(&format!("http://{address}"));

        let records = run(&reqwest::Client::new(), &endpoint, "local/m", limits()).await;

        assert!(
            records
                .iter()
                .all(|record| record.status != BenchStatus::Pass)
        );
    }
}
