use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use futures_util::StreamExt;
use serde_json::{Value, json};

use super::limits::Limits;
use super::retry::{self, RequestFailure};
use super::{BenchRecord, BenchStatus, BenchSuite};
use crate::services::launch::hub_endpoint::HubEndpoint;
use crate::services::sse::{SseFrames, parse_data_frame};

const SIZES: [usize; 3] = [1_000, 10_000, 20_000];
const OUTPUT_TOKENS: usize = 128;

/// Runs the local-model speed cases through the hub.
pub async fn run(model: &str, endpoint: &HubEndpoint, limits: Limits) -> Vec<BenchRecord> {
    let mut records = Vec::new();
    let mut ten_k = None;
    let run_nonce = nonce();

    for prompt_tokens in SIZES {
        let started = Instant::now();
        let started_at = timestamp();
        match request(
            model,
            endpoint,
            prompt_tokens,
            run_nonce,
            limits.request_timeout,
            limits.retry_backoff,
        )
        .await
        {
            Ok(sample) => {
                if prompt_tokens == 10_000 {
                    ten_k = Some(sample.clone());
                }
                records.push(speed_record(
                    model,
                    prompt_tokens,
                    started_at,
                    started.elapsed(),
                    &sample,
                ));
            }
            Err(error) => records.push(error_record(
                model,
                &format!("prompt-{prompt_tokens}"),
                started_at,
                started.elapsed(),
                &error,
            )),
        }
    }

    let started = Instant::now();
    let started_at = timestamp();
    let cache = request(
        model,
        endpoint,
        10_000,
        run_nonce,
        limits.request_timeout,
        limits.retry_backoff,
    )
    .await
    .map(|repeat| cache_metrics(ten_k.as_ref(), &repeat));
    records.push(match cache {
        Ok(metrics) => record(
            model,
            "cache-10k",
            BenchStatus::Pass,
            metrics,
            started_at.clone(),
            started.elapsed(),
            String::new(),
        ),
        Err(error) => error_record(model, "cache-10k", started_at, started.elapsed(), &error),
    });

    records
}

#[derive(Clone)]
struct Sample {
    first_token: Duration,
    elapsed: Duration,
    prompt_tokens: u64,
    completion_tokens: u64,
    cached_tokens: Option<u64>,
    output_events: u64,
}

async fn request(
    model: &str,
    endpoint: &HubEndpoint,
    prompt_tokens: usize,
    request_nonce: u128,
    timeout: Duration,
    retry_backoff: Duration,
) -> Result<Sample, RequestFailure> {
    let body = json!({
        "model": model,
        "messages": [{"role": "user", "content": prompt(request_nonce, prompt_tokens)}],
        "stream": true,
        "stream_options": {"include_usage": true},
        "max_tokens": OUTPUT_TOKENS,
    });
    retry::send(
        || async {
            let started = Instant::now();
            let response = crate::services::http_client::builder()
                .build()
                .map_err(|error| RequestFailure::Body(error.to_string()))?
                .post(format!("{}/chat/completions", endpoint.v1_url()))
                .bearer_auth(endpoint.api_key())
                .timeout(timeout)
                .json(&body)
                .send()
                .await
                .map_err(|error| RequestFailure::from_reqwest(&error))?
                .error_for_status()
                .map_err(|error| RequestFailure::from_reqwest(&error))?;

            let mut frames = SseFrames::new();
            let mut stream = response.bytes_stream();
            let mut first_token = None;
            let mut output_events = 0;
            let mut usage = Value::Null;
            while let Some(chunk) = stream.next().await {
                let chunk = chunk.map_err(|error| RequestFailure::from_reqwest(&error))?;
                for frame in frames.push(&chunk) {
                    let Some(data) = parse_data_frame(&frame) else {
                        continue;
                    };
                    if data == "[DONE]" {
                        continue;
                    }
                    let event: Value = serde_json::from_str(&data)
                        .map_err(|error| RequestFailure::Body(error.to_string()))?;
                    if event["choices"][0]["delta"]["content"].is_string() {
                        first_token.get_or_insert_with(|| started.elapsed());
                        output_events += 1;
                    }
                    if !event["usage"].is_null() {
                        usage = event["usage"].clone();
                    }
                }
            }

            let elapsed = started.elapsed();
            let first_token = first_token.unwrap_or(elapsed);
            Ok(Sample {
                first_token,
                elapsed,
                prompt_tokens: count(&usage, "prompt_tokens"),
                completion_tokens: count(&usage, "completion_tokens"),
                cached_tokens: usage
                    .pointer("/prompt_tokens_details/cached_tokens")
                    .and_then(Value::as_u64),
                output_events,
            })
        },
        retry_backoff,
    )
    .await
}

fn count(value: &Value, field: &str) -> u64 {
    value.get(field).and_then(Value::as_u64).unwrap_or_default()
}

fn prompt(request_nonce: u128, tokens: usize) -> String {
    format!(
        "Benchmark request {request_nonce}. Repeat the following token pattern and then answer with OK:\n{}",
        "alpha beta gamma delta ".repeat(tokens.div_ceil(4))
    )
}

fn nonce() -> u128 {
    static LAST_NONCE: AtomicU64 = AtomicU64::new(0);
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    let now = u64::try_from(now).unwrap_or(u64::MAX);
    let mut previous = LAST_NONCE.load(Ordering::Relaxed);
    loop {
        let next = previous.max(now).saturating_add(1);
        match LAST_NONCE.compare_exchange_weak(previous, next, Ordering::Relaxed, Ordering::Relaxed)
        {
            Ok(_) => return u128::from(next),
            Err(current) => previous = current,
        }
    }
}

#[allow(
    clippy::cast_precision_loss,
    reason = "Token counts are benchmark metrics and stay well below 2^53"
)]
fn speed_record(
    model: &str,
    prompt_tokens: usize,
    started_at: String,
    wall_s: Duration,
    sample: &Sample,
) -> BenchRecord {
    let prefill_seconds = sample.first_token.as_secs_f64().max(f64::EPSILON);
    let decode_seconds = sample.elapsed.saturating_sub(sample.first_token);
    let decode_seconds = decode_seconds.as_secs_f64().max(f64::EPSILON);
    record(
        model,
        &format!("prompt-{prompt_tokens}"),
        BenchStatus::Pass,
        json!({
            "ttft_s": sample.first_token.as_secs_f64(),
            "prefill_tps": sample.prompt_tokens as f64 / prefill_seconds,
            "decode_tps": sample.completion_tokens as f64 / decode_seconds,
            "output_events": sample.output_events,
            "prompt_tokens": sample.prompt_tokens,
            "completion_tokens": sample.completion_tokens,
        }),
        started_at,
        wall_s,
        String::new(),
    )
}

#[allow(
    clippy::cast_precision_loss,
    reason = "Token counts are benchmark metrics and stay well below 2^53"
)]
fn cache_metrics(first: Option<&Sample>, repeat: &Sample) -> Value {
    let (hit_rate, source) = repeat.cached_tokens.map_or_else(
        || {
            let improvement = first.map_or(0.0, |sample| {
                let cold = sample.first_token.as_secs_f64();
                if cold <= 0.0 {
                    0.0
                } else {
                    (1.0 - repeat.first_token.as_secs_f64() / cold).clamp(0.0, 1.0)
                }
            });
            (improvement, "ttft_ratio")
        },
        |cached| {
            let prompt = repeat.prompt_tokens.max(1);
            ((cached as f64) / prompt as f64, "usage")
        },
    );
    json!({
        "cache_hit_rate": hit_rate,
        "cache_hit_source": source,
        "prompt_tokens": repeat.prompt_tokens,
        "cached_tokens": repeat.cached_tokens,
        "first_ttft_s": repeat.first_token.as_secs_f64(),
        "cold_ttft_s": first.map(|sample| sample.first_token.as_secs_f64()),
    })
}

fn record(
    model: &str,
    case: &str,
    status: BenchStatus,
    metrics: Value,
    started_at: String,
    wall_s: Duration,
    detail: String,
) -> BenchRecord {
    BenchRecord {
        schema: 1,
        model: model.to_owned(),
        suite: BenchSuite::Speed,
        case: case.to_owned(),
        status,
        metrics,
        started_at,
        wall_s: wall_s.as_secs_f64(),
        detail,
    }
}

fn error_record(
    model: &str,
    case: &str,
    started_at: String,
    wall_s: Duration,
    error: &RequestFailure,
) -> BenchRecord {
    let status = if error.is_timeout() {
        BenchStatus::Timeout
    } else {
        BenchStatus::Error
    };
    record(
        model,
        case,
        status,
        json!({}),
        started_at,
        wall_s,
        error.to_string(),
    )
}

fn timestamp() -> String {
    let seconds = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs();
    let days = i64::try_from(seconds / 86_400).unwrap_or_default();
    let seconds_of_day = seconds % 86_400;
    let hour = seconds_of_day / 3_600;
    let minute = seconds_of_day / 60 % 60;
    let second = seconds_of_day % 60;
    let year_and_day = civil_date(days);
    format!(
        "{:04}-{:02}-{:02}T{:02}:{:02}:{:02}Z",
        year_and_day.0, year_and_day.1, year_and_day.2, hour, minute, second
    )
}

fn civil_date(days_since_epoch: i64) -> (i64, u32, u32) {
    let adjusted = days_since_epoch + 719_468;
    let era = if adjusted >= 0 {
        adjusted
    } else {
        adjusted - 146_096
    } / 146_097;
    let day_of_era = adjusted - era * 146_097;
    let year_of_era =
        (day_of_era - day_of_era / 1_460 + day_of_era / 36_524 - day_of_era / 146_096) / 365;
    let mut year = year_of_era + era * 400;
    let day_of_year = day_of_era - (365 * year_of_era + year_of_era / 4 - year_of_era / 100);
    let month_prime = (5 * day_of_year + 2) / 153;
    let day = day_of_year - (153 * month_prime + 2) / 5 + 1;
    let month = if month_prime < 10 {
        month_prime + 3
    } else {
        month_prime - 9
    };
    if month <= 2 {
        year += 1;
    }
    (
        year,
        u32::try_from(month).unwrap_or(1),
        u32::try_from(day).unwrap_or(1),
    )
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::Duration;

    use axum::extract::State;
    use axum::http::StatusCode;
    use axum::response::IntoResponse;
    use axum::routing::post;
    use axum::{Json, Router};
    use serde_json::{Value, json};

    use super::{Limits, Sample, cache_metrics, civil_date, run, speed_record, timestamp};
    use crate::services::bench::BenchStatus;
    use crate::services::launch::hub_endpoint::HubEndpoint;

    async fn stub(body: impl Fn(usize) -> Vec<String> + Send + Sync + 'static) -> String {
        stub_with_delay(body, Duration::ZERO).await
    }

    async fn stub_with_delay(
        body: impl Fn(usize) -> Vec<String> + Send + Sync + 'static,
        delay: Duration,
    ) -> String {
        let state = Arc::new(StubState {
            requests: AtomicUsize::new(0),
            body: Box::new(body),
            delay,
        });
        let app = Router::new()
            .route("/v1/chat/completions", post(chat))
            .with_state(state);
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        format!("http://{address}")
    }

    struct StubState {
        requests: AtomicUsize,
        body: Box<dyn Fn(usize) -> Vec<String> + Send + Sync>,
        delay: Duration,
    }

    async fn chat(
        State(state): State<Arc<StubState>>,
        Json(request): Json<Value>,
    ) -> impl IntoResponse {
        assert_eq!(request["stream"], true);
        assert_eq!(request["stream_options"]["include_usage"], true);
        assert!(request["messages"][0]["content"].as_str().unwrap().len() > 1_000);
        tokio::time::sleep(state.delay).await;
        let body = (state.body)(state.requests.fetch_add(1, Ordering::SeqCst));
        let stream = futures_util::stream::iter(body.into_iter().map(Ok::<_, std::io::Error>));
        (StatusCode::OK, axum::body::Body::from_stream(stream))
    }

    fn endpoint(url: &str) -> HubEndpoint {
        HubEndpoint::from_lookup(|name| match name {
            "LLM_HUB_URL" => Some(url.to_owned()),
            "LLM_HUB_API_KEY" => Some("test-key".to_owned()),
            _ => None,
        })
    }

    fn event(content: Option<&str>, usage: Option<Value>) -> String {
        let mut value = json!({"choices": [{"delta": {}}]});
        if let Some(content) = content {
            value["choices"][0]["delta"]["content"] = json!(content);
        }
        if let Some(usage) = usage {
            value["usage"] = usage;
        }
        format!("data: {value}\n\n")
    }

    #[tokio::test]
    async fn run_measures_sizes_and_cache_usage() {
        let url = stub(|request| {
            vec![
                event(Some("o"), None),
                event(
                    None,
                    Some(json!({
                        "prompt_tokens": 10_000,
                        "completion_tokens": 12,
                        "prompt_tokens_details": {"cached_tokens": if request == 3 { 7_500 } else { 0 }}
                    })),
                ),
                "data: [DONE]\n\n".to_owned(),
            ]
        })
        .await;

        let records = run("local/m", &endpoint(&url), Limits::default()).await;

        assert_eq!(records.len(), 4);
        assert!(
            records
                .iter()
                .all(|record| record.status == BenchStatus::Pass)
        );
        assert_eq!(records[0].case, "prompt-1000");
        assert_eq!(records[1].case, "prompt-10000");
        assert_eq!(records[2].case, "prompt-20000");
        assert_eq!(records[3].metrics["cache_hit_rate"], 0.75);
        assert_eq!(records[3].metrics["cache_hit_source"], "usage");
    }

    #[test]
    fn speed_prompts_are_unique_between_runs_but_repeat_for_cache_probe() {
        let first_run = super::nonce();
        let second_run = super::nonce();
        let cold = super::prompt(first_run, 10_000);
        let cache_probe = super::prompt(first_run, 10_000);
        let next_run = super::prompt(second_run, 10_000);

        assert_eq!(cold, cache_probe);
        assert_ne!(cold, next_run);
    }

    #[test]
    fn speed_metrics_use_prompt_and_completion_tokens() {
        let sample = Sample {
            first_token: Duration::from_secs(2),
            elapsed: Duration::from_secs(4),
            prompt_tokens: 1_000,
            completion_tokens: 20,
            cached_tokens: None,
            output_events: 4,
        };

        let record = speed_record(
            "local/m",
            1_000,
            "2026-11-30T00:00:00Z".to_owned(),
            Duration::from_secs(4),
            &sample,
        );

        assert_eq!(record.metrics["ttft_s"], 2.0);
        assert_eq!(record.metrics["prefill_tps"], 500.0);
        assert_eq!(record.metrics["decode_tps"], 10.0);
    }

    #[test]
    fn cache_metrics_fall_back_to_ttft_ratio() {
        let cold = Sample {
            first_token: Duration::from_secs(4),
            elapsed: Duration::from_secs(5),
            prompt_tokens: 10_000,
            completion_tokens: 10,
            cached_tokens: None,
            output_events: 1,
        };
        let mut warm = cold.clone();
        warm.first_token = Duration::from_secs(1);

        let metrics = cache_metrics(Some(&cold), &warm);

        assert_eq!(metrics["cache_hit_rate"], 0.75);
        assert_eq!(metrics["cache_hit_source"], "ttft_ratio");
    }

    #[test]
    fn timestamps_are_utc_iso_8601() {
        assert_eq!(civil_date(0), (1970, 1, 1));
        assert_eq!(civil_date(20_757), (2026, 10, 31));
        assert!(timestamp().ends_with('Z'));
        assert_eq!(timestamp().len(), 20);
    }

    #[tokio::test]
    async fn http_errors_become_error_records() {
        let app = Router::new().route(
            "/v1/chat/completions",
            post(|| async { StatusCode::INTERNAL_SERVER_ERROR }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

        let records = run(
            "local/m",
            &endpoint(&format!("http://{address}")),
            Limits::default(),
        )
        .await;

        assert!(
            records
                .iter()
                .all(|record| record.status == BenchStatus::Error)
        );
        assert!(records.iter().all(|record| !record.detail.is_empty()));
    }

    #[tokio::test]
    async fn malformed_streams_become_error_records() {
        let url = stub(|_| vec!["data: not-json\n\n".to_owned()]).await;

        let records = run("local/m", &endpoint(&url), Limits::default()).await;

        assert!(
            records
                .iter()
                .all(|record| record.status == BenchStatus::Error)
        );
    }

    #[tokio::test]
    async fn request_timeout_becomes_a_timeout_record() {
        let url = stub_with_delay(|_| vec![], Duration::from_millis(300)).await;
        let limits = Limits {
            request_timeout: Duration::from_millis(20),
            retry_backoff: Duration::ZERO,
            ..Limits::default()
        };

        let records = run("local/m", &endpoint(&url), limits).await;

        assert!(
            records
                .iter()
                .all(|record| record.status == BenchStatus::Timeout)
        );
    }
}
