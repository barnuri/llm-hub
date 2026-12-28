//! Opt-in OTLP/HTTP JSON telemetry for the hub (APM1 contract).
//! Off unless `OTEL_EXPORTER_OTLP_ENDPOINT` is a valid http(s) base and `OTEL_SDK_DISABLED` is not `true`.
//! Spans carry only fixed names, an outcome class and a safe model id. Export is best effort off the request path.

use std::collections::HashMap;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde_json::{Value, json};
use tokio::sync::mpsc::{Sender, channel};

use crate::utils::hex::to_hex;

pub const OP_ROUTE: &str = "hub.proxy.route";
pub const OP_PROVIDER: &str = "hub.provider.call";
pub const OP_OUTCOME: &str = "hub.outcome.write";

const QUEUE: usize = 256;
const BATCH: usize = 64;
const FLUSH: Duration = Duration::from_secs(2);
const POST_TIMEOUT: Duration = Duration::from_secs(2);

/// How an operation ended. Rendered as the `outcome` attribute.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Outcome {
    Ok,
    Error,
    Quota,
    Unavailable,
    Unsupported,
    InvalidModel,
    Timeout,
    Cancelled,
}

impl Outcome {
    fn label(self) -> &'static str {
        match self {
            Self::Ok => "ok",
            Self::Error => "error",
            Self::Quota => "quota",
            Self::Unavailable => "unavailable",
            Self::Unsupported => "unsupported",
            Self::InvalidModel => "invalid_model",
            Self::Timeout => "timeout",
            Self::Cancelled => "cancelled",
        }
    }

    /// Class of an upstream HTTP status.
    pub fn from_status(status: u16) -> Self {
        Self::from_response(status, None)
    }

    /// Use the same evidence as the error report without exporting the response text.
    pub fn from_response(status: u16, reason: Option<&str>) -> Self {
        use crate::services::error_class::{ErrorClass, classify};
        match status {
            408 | 504 => Self::Timeout,
            400..=599 => match classify(reason, status) {
                ErrorClass::Quota | ErrorClass::Entitlement | ErrorClass::Budget => Self::Quota,
                ErrorClass::Unavailable => Self::Unavailable,
                ErrorClass::Unsupported => Self::Unsupported,
                ErrorClass::InvalidModel => Self::InvalidModel,
                ErrorClass::Real | ErrorClass::Recovered => Self::Error,
            },
            _ => Self::Ok,
        }
    }
}

/// W3C trace context of one span. `sampled` mirrors the trace-flags sampled bit.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SpanCtx {
    pub trace_id: String,
    pub span_id: String,
    pub parent_id: Option<String>,
    pub flags: String,
    /// The exporter of the hub that owns this span. `None` records nothing.
    sink: Option<Sink>,
}

impl SpanCtx {
    /// Binds this span to the exporter of one hub, so its children export there too.
    #[must_use]
    pub fn with_sink(mut self, sink: Option<Sink>) -> Self {
        self.sink = sink;
        self
    }

    /// A fresh child of a validated `traceparent`, or a new sampled root without one.
    pub fn child_of(parent: Option<&str>) -> Self {
        let span_id = to_hex(&rand::random::<[u8; 8]>());
        match parent.and_then(parse_traceparent) {
            Some((trace_id, parent_id, flags)) => Self {
                trace_id,
                span_id,
                parent_id: Some(parent_id),
                flags,
                sink: None,
            },
            None => Self {
                trace_id: to_hex(&rand::random::<[u8; 16]>()),
                span_id,
                parent_id: None,
                flags: "01".into(),
                sink: None,
            },
        }
    }

    /// A fresh child of this span.
    pub fn child(&self) -> Self {
        Self::child_of(Some(&self.traceparent())).with_sink(self.sink.clone())
    }

    pub fn traceparent(&self) -> String {
        format!("00-{}-{}-{}", self.trace_id, self.span_id, self.flags)
    }

    fn sampled(&self) -> bool {
        u8::from_str_radix(&self.flags, 16).is_ok_and(|f| f & 1 == 1)
    }
}

fn parse_traceparent(value: &str) -> Option<(String, String, String)> {
    let parts: Vec<&str> = value.split('-').collect();
    let [version, trace, parent, flags] = parts.as_slice() else {
        return None;
    };
    let hex = |s: &str, len: usize| {
        s.len() == len && s.bytes().all(|b| b.is_ascii_hexdigit()) && !s.bytes().all(|b| b == b'0')
    };
    let flags_ok = flags.len() == 2 && flags.bytes().all(|b| b.is_ascii_hexdigit());
    (version.len() == 2 && *version != "ff" && hex(trace, 32) && hex(parent, 16) && flags_ok).then(
        || {
            (
                trace.to_ascii_lowercase(),
                parent.to_ascii_lowercase(),
                flags.to_ascii_lowercase(),
            )
        },
    )
}

/// One finished operation.
#[derive(Clone, Debug)]
pub struct Finished {
    pub ctx: SpanCtx,
    pub operation: &'static str,
    pub outcome: Outcome,
    pub model: String,
    pub start_ns: u128,
    pub end_ns: u128,
}

/// `model` when it is a plain catalog identifier, else `unknown`.
pub fn safe_model(model: &str) -> String {
    let plain = !model.is_empty()
        && model.len() <= 64
        && model
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-' | b':' | b'/'));
    if plain { model } else { "unknown" }.to_owned()
}

pub fn now_ns() -> u128 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos())
}

/// A valid exporter base, without a trailing slash. `None` for a missing, disabled or malformed setting.
pub fn parse_endpoint(endpoint: Option<&str>, disabled: Option<&str>) -> Option<String> {
    if disabled.is_some_and(|v| v.trim().eq_ignore_ascii_case("true")) {
        return None;
    }
    let base = endpoint?.trim();
    let rest = base
        .strip_prefix("http://")
        .or_else(|| base.strip_prefix("https://"))?;
    let host = rest.split('/').next().unwrap_or_default();
    let bad = host.is_empty()
        || host.contains('@')
        || rest.contains(['?', '#', ' '])
        || base.bytes().any(|b| b.is_ascii_control());
    (!bad).then(|| base.trim_end_matches('/').to_owned())
}

fn attr(key: &str, value: &str) -> Value {
    json!({ "key": key, "value": { "stringValue": value } })
}

fn resource() -> Value {
    json!({ "attributes": [attr("service.name", "llm-hub")] })
}

fn attrs(done: &Finished) -> Vec<Value> {
    vec![
        attr("operation", done.operation),
        attr("outcome", done.outcome.label()),
        attr("model", &done.model),
    ]
}

/// OTLP/HTTP JSON trace body for sampled spans.
pub fn traces_body(batch: &[Finished]) -> Value {
    let spans: Vec<Value> = batch
        .iter()
        .filter(|d| d.ctx.sampled())
        .map(|d| {
            let mut span = json!({
                "traceId": d.ctx.trace_id,
                "spanId": d.ctx.span_id,
                "name": d.operation,
                "kind": if d.operation == OP_PROVIDER { 3 } else { 1 },
                "startTimeUnixNano": d.start_ns.to_string(),
                "endTimeUnixNano": d.end_ns.to_string(),
                "attributes": attrs(d),
                "status": { "code": match d.outcome {
                    Outcome::Quota | Outcome::Unavailable | Outcome::Unsupported | Outcome::InvalidModel => 0,
                    Outcome::Ok => 1,
                    Outcome::Error | Outcome::Timeout | Outcome::Cancelled => 2,
                } },
            });
            if let Some(parent) = &d.ctx.parent_id {
                span["parentSpanId"] = json!(parent);
            }
            span
        })
        .collect();
    json!({ "resourceSpans": [{
        "resource": resource(),
        "scopeSpans": [{ "scope": { "name": "llm-hub" }, "spans": spans }],
    }] })
}

/// OTLP/HTTP JSON metrics body: one delta histogram point per operation (every operation, sampled or not).
pub fn metrics_body(batch: &[Finished]) -> Value {
    let points: Vec<Value> = batch
        .iter()
        .map(|d| {
            let secs = Duration::from_nanos(
                u64::try_from(d.end_ns.saturating_sub(d.start_ns)).unwrap_or(u64::MAX),
            )
            .as_secs_f64();
            json!({
                "startTimeUnixNano": d.start_ns.to_string(),
                "timeUnixNano": d.end_ns.to_string(),
                "count": 1,
                "sum": secs,
                "bucketCounts": [1],
                "explicitBounds": [],
                "attributes": attrs(d),
            })
        })
        .collect();
    json!({ "resourceMetrics": [{
        "resource": resource(),
        "scopeMetrics": [{ "scope": { "name": "llm-hub" }, "metrics": [{
            "name": "agent.operation.duration",
            "unit": "s",
            "histogram": { "aggregationTemporality": 1, "dataPoints": points },
        }] }],
    }] })
}

/// Bounded, non-blocking exporter. `record` never waits and never fails the caller.
#[derive(Clone, Debug)]
pub struct Sink {
    tx: Sender<Finished>,
}

impl PartialEq for Sink {
    fn eq(&self, other: &Self) -> bool {
        self.tx.same_channel(&other.tx)
    }
}

impl Eq for Sink {}

impl Sink {
    /// Starts the export task of a hub from its variables: `OTEL_EXPORTER_OTLP_ENDPOINT`,
    /// `OTEL_SDK_DISABLED` and the optional `LLM_HUB_APM_FLUSH_MS`. Needs a Tokio runtime.
    /// Returns `None` when export is off or there is no runtime.
    pub fn from_vars(vars: &HashMap<String, String>) -> Option<Self> {
        let base = parse_endpoint(
            vars.get("OTEL_EXPORTER_OTLP_ENDPOINT").map(String::as_str),
            vars.get("OTEL_SDK_DISABLED").map(String::as_str),
        )?;
        let flush = vars
            .get("LLM_HUB_APM_FLUSH_MS")
            .and_then(|v| v.parse::<u64>().ok())
            .filter(|ms| *ms > 0)
            .map_or(FLUSH, Duration::from_millis);
        Self::start_with(&base, flush)
    }

    fn start_with(base: &str, flush: Duration) -> Option<Self> {
        let handle = tokio::runtime::Handle::try_current().ok()?;
        let (tx, mut rx) = channel::<Finished>(QUEUE);
        let client = reqwest::Client::builder()
            .timeout(POST_TIMEOUT)
            .build()
            .ok()?;
        let base = base.to_owned();
        handle.spawn(async move {
            let mut batch = Vec::with_capacity(BATCH);
            loop {
                let mut idle = false;
                match tokio::time::timeout(flush, rx.recv()).await {
                    Ok(Some(item)) => batch.push(item),
                    Ok(None) => break,
                    Err(_) => idle = true,
                }
                if batch.len() >= BATCH || (!batch.is_empty() && idle) {
                    post(&client, &base, std::mem::take(&mut batch)).await;
                }
            }
            if !batch.is_empty() {
                post(&client, &base, batch).await;
            }
        });
        Some(Self { tx })
    }

    pub fn record(&self, done: Finished) {
        // A full queue drops the sample: telemetry never slows a request.
        let _ = self.tx.try_send(done);
    }
}

async fn post(client: &reqwest::Client, base: &str, batch: Vec<Finished>) {
    for (path, body) in [
        ("/v1/traces", traces_body(&batch)),
        ("/v1/metrics", metrics_body(&batch)),
    ] {
        // No retry, and the error text stays out of the logs: it can hold the endpoint URL.
        if client
            .post(format!("{base}{path}"))
            .json(&body)
            .send()
            .await
            .is_err()
        {
            tracing::debug!("apm export failed");
        }
    }
}

tokio::task_local! {
    static CURRENT: SpanCtx;
}

/// Runs `fut` with `ctx` as the current span, so inner operations parent to it.
pub async fn scope<F: std::future::Future>(ctx: SpanCtx, fut: F) -> F::Output {
    CURRENT.scope(ctx, fut).await
}

/// The current span, when a `scope` is active.
pub fn current() -> Option<SpanCtx> {
    CURRENT.try_with(SpanCtx::clone).ok()
}

/// Records a finished operation to the exporter its span is bound to.
pub fn record(done: Finished) {
    if let Some(sink) = done.ctx.sink.clone() {
        sink.record(done);
    }
}

/// Records an operation that started at `start` (a monotonic instant) and ends now.
pub fn finish(
    ctx: SpanCtx,
    operation: &'static str,
    outcome: Outcome,
    model: &str,
    start: std::time::Instant,
) {
    if ctx.sink.is_none() {
        return;
    }
    let end_ns = now_ns();
    let start_ns = end_ns.saturating_sub(start.elapsed().as_nanos());
    record(Finished {
        ctx,
        operation,
        outcome,
        model: safe_model(model),
        start_ns,
        end_ns,
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    const PARENT: &str = "00-4bf92f3577b34da6a3ce929d0e0e4736-00f067aa0ba902b7-01";

    fn done(ctx: SpanCtx, outcome: Outcome) -> Finished {
        Finished {
            ctx,
            operation: OP_PROVIDER,
            outcome,
            model: "p/m".into(),
            start_ns: 1_000_000_000,
            end_ns: 3_500_000_000,
        }
    }

    #[test]
    fn config_is_off_disabled_or_malformed() {
        assert_eq!(parse_endpoint(None, None), None);
        assert_eq!(parse_endpoint(Some("http://h:4318"), Some("true")), None);
        for bad in [
            "ftp://h",
            "h:4318",
            "http://",
            "http://u:p@h",
            "http://h?x=1",
            "http://h /x",
            "",
        ] {
            assert_eq!(parse_endpoint(Some(bad), None), None, "{bad}");
        }
        assert_eq!(
            parse_endpoint(Some("http://h:4318/"), Some("false")).as_deref(),
            Some("http://h:4318")
        );
    }

    #[test]
    fn child_keeps_trace_and_sampling_with_fresh_span() {
        let c = SpanCtx::child_of(Some(PARENT));
        assert_eq!(c.trace_id, "4bf92f3577b34da6a3ce929d0e0e4736");
        assert_eq!(c.parent_id.as_deref(), Some("00f067aa0ba902b7"));
        assert_ne!(c.span_id, "00f067aa0ba902b7");
        let grand = c.child();
        assert_eq!(grand.trace_id, c.trace_id);
        assert_eq!(grand.parent_id.as_deref(), Some(c.span_id.as_str()));
        let bad = SpanCtx::child_of(Some("00-zz-00f067aa0ba902b7-01"));
        assert_eq!(bad.parent_id, None);
        assert_eq!(bad.trace_id.len(), 32);
        let off = SpanCtx::child_of(Some(&PARENT.replace("-01", "-00")));
        assert!(!off.sampled());
        assert!(
            traces_body(&[done(off, Outcome::Ok)])["resourceSpans"][0]["scopeSpans"][0]["spans"]
                .as_array()
                .is_some_and(Vec::is_empty)
        );
    }

    #[test]
    fn model_call_warnings_keep_their_outcomes_and_unset_status() {
        for (status, reason, label) in [
            (503, "High demand", "unavailable"),
            (404, "Provider returned error", "unavailable"),
            (
                400,
                "Model requires a non-empty 'tools' array",
                "unsupported",
            ),
            (404, "page not found", "invalid_model"),
            (402, "You need a subscription", "quota"),
        ] {
            let outcome = Outcome::from_response(status, Some(reason));
            assert_eq!(outcome.label(), label);
            let body = traces_body(&[done(SpanCtx::child_of(Some(PARENT)), outcome)]);
            assert_eq!(
                body["resourceSpans"][0]["scopeSpans"][0]["spans"][0]["status"]["code"],
                0
            );
        }
    }

    #[test]
    fn payloads_follow_contract_and_leak_nothing() {
        let ctx = SpanCtx::child_of(Some(PARENT));
        let body = metrics_body(&[done(ctx.clone(), Outcome::Quota)]);
        let h = &body["resourceMetrics"][0]["scopeMetrics"][0]["metrics"][0];
        assert_eq!(h["name"], "agent.operation.duration");
        assert_eq!(h["histogram"]["aggregationTemporality"], 1);
        let p = &h["histogram"]["dataPoints"][0];
        assert_eq!(p["sum"], 2.5);
        assert_eq!(p["bucketCounts"], json!([1]));
        assert_eq!(p["explicitBounds"], json!([]));
        let text = p["attributes"].to_string();
        assert!(text.contains("quota") && text.contains(OP_PROVIDER));
        let quota = traces_body(&[done(ctx.clone(), Outcome::Quota)]);
        let warning = &quota["resourceSpans"][0]["scopeSpans"][0]["spans"][0];
        assert_eq!(warning["status"]["code"], 0);
        assert!(warning["attributes"].to_string().contains("quota"));
        let budget = traces_body(&[done(ctx.clone(), Outcome::from_status(402))]);
        let warning = &budget["resourceSpans"][0]["scopeSpans"][0]["spans"][0];
        assert_eq!(warning["status"]["code"], 0);
        assert!(warning["attributes"].to_string().contains("quota"));
        let model = Outcome::from_response(404, Some("model_not_found"));
        let trace = traces_body(&[done(ctx.clone(), model)]);
        let span = &trace["resourceSpans"][0]["scopeSpans"][0]["spans"][0];
        assert_eq!(span["status"]["code"], 0);
        assert!(span["attributes"].to_string().contains("invalid_model"));
        assert_eq!(Outcome::from_status(404), Outcome::Error);
        let t = traces_body(&[done(ctx, Outcome::Error)]);
        let span = &t["resourceSpans"][0]["scopeSpans"][0]["spans"][0];
        assert_eq!(span["parentSpanId"], "00f067aa0ba902b7");
        assert_eq!(span["startTimeUnixNano"], "1000000000");
        assert_eq!(span["status"]["code"], 2);
        assert_eq!(
            t["resourceSpans"][0]["resource"]["attributes"][0]["value"]["stringValue"],
            "llm-hub"
        );
    }

    #[test]
    fn model_and_status_are_classified() {
        assert_eq!(safe_model("openai/gpt-5.1"), "openai/gpt-5.1");
        for bad in ["", "a b", "sk-secret?x=1", &"a".repeat(65)] {
            assert_eq!(
                safe_model(bad),
                if bad == "sk-secret?x=1" || bad.contains(' ') || bad.is_empty() || bad.len() > 64 {
                    "unknown"
                } else {
                    bad
                }
            );
        }
        assert_eq!(Outcome::from_status(200), Outcome::Ok);
        assert_eq!(Outcome::from_status(429), Outcome::Quota);
        assert_eq!(
            Outcome::from_response(502, Some("Budget exceeded")),
            Outcome::Quota
        );
        assert_eq!(
            Outcome::from_response(403, Some("insufficient_quota")),
            Outcome::Quota
        );
        assert_eq!(
            Outcome::from_response(429, Some("request too large")),
            Outcome::Error
        );
        assert_eq!(
            Outcome::from_response(504, Some("rate limited")),
            Outcome::Timeout
        );
        assert_eq!(Outcome::from_status(504), Outcome::Timeout);
        assert_eq!(Outcome::from_status(500), Outcome::Error);
    }

    #[tokio::test]
    async fn scope_links_inner_spans_to_the_route_span() {
        assert!(current().is_none());
        let route = SpanCtx::child_of(Some(PARENT));
        let inner = scope(route.clone(), async { current().map(|c| c.child()) }).await;
        let inner = inner.expect("scope active");
        assert_eq!(inner.trace_id, route.trace_id);
        assert_eq!(inner.parent_id.as_deref(), Some(route.span_id.as_str()));
        assert!(current().is_none());
    }

    #[test]
    fn disabled_state_records_nothing() {
        // A span with no exporter records nothing.
        finish(
            SpanCtx::child_of(None),
            OP_ROUTE,
            Outcome::Ok,
            "m",
            std::time::Instant::now(),
        );
    }

    #[tokio::test]
    async fn exports_to_loopback_and_survives_outage() {
        let server = MockServer::start().await;
        for p in ["/v1/traces", "/v1/metrics"] {
            Mock::given(method("POST"))
                .and(path(p))
                .respond_with(ResponseTemplate::new(200))
                .expect(1)
                .mount(&server)
                .await;
        }
        let sink = Sink::start_with(&server.uri(), Duration::from_millis(20)).expect("runtime");
        sink.record(done(SpanCtx::child_of(Some(PARENT)), Outcome::Ok));
        for _ in 0..100 {
            if server
                .received_requests()
                .await
                .is_some_and(|r| r.len() >= 2)
            {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        server.verify().await;

        // Outage: closed port. record stays non-blocking and never panics.
        let dead =
            Sink::start_with("http://127.0.0.1:9", Duration::from_millis(20)).expect("runtime");
        for _ in 0..(QUEUE * 2) {
            dead.record(done(SpanCtx::child_of(None), Outcome::Error));
        }
    }
}
