//! Reporting classes for historical rows, live stats and telemetry.

use axum::http::StatusCode;
use rusqlite::functions::FunctionFlags;
use serde::Serialize;
use serde_json::Value;

use crate::consts::ERROR_STATUS_MIN;

/// The text `record_failure` stores for an attempt the hub retried on a fallback.
const FALLBACK_MARK: &str = "retried on the next fallback";
/// Phrases of a hard entitlement failure: no balance, no package, a spent free plan.
pub const ENTITLEMENT_PHRASES: [&str; 4] = [
    "insufficient balance",
    "no resource package",
    "free usage limit reached",
    "insufficient_quota",
];
/// Shown in place of an error text that is binary (an encoded body the hub could not decode).
pub const UNREADABLE_REASON: &str = "upstream error body was compressed and could not be decoded";
/// Replacement characters or control bytes that make a text binary.
const BINARY_MIN: usize = 3;

/// What a failed row means for the client.
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, serde::Deserialize, utoipa::ToSchema,
)]
#[serde(rename_all = "snake_case")]
pub enum ErrorClass {
    /// The client saw this failure.
    Real,
    /// The hub retried the attempt on a fallback, so the client did not see it.
    Recovered,
    /// The key or model has no balance or plan. The hub cools it for hours; it is not a request error.
    Entitlement,
    /// The provider explicitly reported a rate limit, spent budget or exhausted quota.
    Quota,
    /// The provider rejected a model identifier or retired the model.
    InvalidModel,
    Unavailable,
    Unsupported,
    /// A provider spending limit or credit balance ran out.
    Budget,
}

impl ErrorClass {
    pub fn reset_ms(self, reason: Option<&str>, timestamp: u64) -> Option<u64> {
        if !matches!(self, Self::Quota | Self::Budget | Self::Entitlement) {
            return None;
        }
        let text = reason?;
        let body = serde_json::from_str(text).unwrap_or(Value::Null);
        provider_reset(&body, text, timestamp)
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Real => "real",
            Self::Recovered => "recovered",
            Self::Entitlement => "entitlement",
            Self::Quota => "quota",
            Self::Budget => "budget",
            Self::InvalidModel => "invalid_model",
            Self::Unavailable => "unavailable",
            Self::Unsupported => "unsupported",
        }
    }
}

/// Use explicit provider hints only. Routing also supplies default cooldowns, which are estimates.
pub fn provider_reset(body: &Value, text: &str, timestamp: u64) -> Option<u64> {
    for path in [
        "/error/reset_at_ms",
        "/reset_at_ms",
        "/error/resets_at",
        "/resets_at",
        "/error/metadata/headers/X-RateLimit-Reset",
    ] {
        if let Some(raw) = body
            .pointer(path)
            .and_then(|v| v.as_u64().or_else(|| v.as_str()?.parse().ok()))
        {
            return if path.ends_with("_ms") || raw > 100_000_000_000 {
                Some(raw)
            } else if raw > 1_000_000_000 {
                raw.checked_mul(1000)
            } else {
                timestamp.checked_add(raw.checked_mul(1000)?)
            };
        }
    }
    let wait = crate::services::rate_limit::body_retry_delay(body, text)?;
    if wait >= crate::services::rate_limit::HINT_CAP {
        return None;
    }
    timestamp.checked_add(u64::try_from(wait.as_millis()).ok()?)
}

/// True when `message` says the key has no balance or plan, so retrying cannot help for hours.
#[must_use]
pub fn is_entitlement(message: &str) -> bool {
    let lower = message.to_ascii_lowercase();
    ENTITLEMENT_PHRASES.iter().any(|p| lower.contains(p))
}

/// The class of one failed row.
#[must_use]
pub fn classify(error: Option<&str>, status: u16) -> ErrorClass {
    classify_for_report(error, status, true)
}

/// The JSON store needs the previous classification to avoid subtracting a warning twice.
pub(crate) fn classify_for_report(
    error: Option<&str>,
    status: u16,
    payment_warnings: bool,
) -> ErrorClass {
    let text = error.unwrap_or_default().to_ascii_lowercase();
    if text.contains(FALLBACK_MARK) {
        return ErrorClass::Recovered;
    }
    let code = StatusCode::from_u16(status).ok();
    if matches!(
        code,
        Some(StatusCode::UNAUTHORIZED | StatusCode::REQUEST_TIMEOUT | StatusCode::GATEWAY_TIMEOUT)
    ) || (payment_warnings && matches!(status, 500 | 422))
        || [
            "request too large",
            "request entity too large",
            "payload too large",
            "context length exceeded",
            "context_length_exceeded",
            "invalid api key",
            "invalid token",
            "invalid credentials",
            "authentication_error",
            "forbidden",
            "invalid_api_key",
            "invalid request",
            "timed out",
            "timeout",
            "invalid configuration",
            "unauthorized",
            "authentication failed",
            "permission denied",
            "access denied",
            "do not have access",
            "not authorized",
            "invalid_model_config",
            "invalid_model_format",
            "invalid_model_parameter",
            "unknown_model_architecture",
            "invalid model config",
            "invalid model name format",
            "invalid model format",
            "invalid model path",
            "invalid model settings",
            "invalid model parameter",
            "unknown model architecture",
            "invalid model response",
        ]
        .iter()
        .any(|reason| text.contains(reason))
    {
        return ErrorClass::Real;
    }
    if payment_warnings
        && (code == Some(StatusCode::PAYMENT_REQUIRED)
            || text.contains("insufficient balance")
            || budget_reason(&text))
    {
        return ErrorClass::Budget;
    }
    if payment_warnings && let Some(class) = model_call_warning(status, text.trim()) {
        return class;
    }
    if ENTITLEMENT_PHRASES.iter().any(|p| text.contains(p)) {
        return ErrorClass::Entitlement;
    }
    if code != Some(StatusCode::FORBIDDEN) && text.contains("model") && invalid_model(&text) {
        return ErrorClass::InvalidModel;
    }
    if !payment_warnings && budget_reason(&text) {
        return ErrorClass::Budget;
    }
    if code == Some(StatusCode::TOO_MANY_REQUESTS) || quota_reason(&text) {
        return ErrorClass::Quota;
    }
    ErrorClass::Real
}

/// Only upstream model attempts enter the request history. Match the entire generic
/// 404 body so that messages about an unrelated URL stay visible as errors.
fn model_call_warning(status: u16, text: &str) -> Option<ErrorClass> {
    match status {
        503 if text.contains("high demand") => Some(ErrorClass::Unavailable),
        400 | 503 if text.contains("degraded function cannot be invoked") => {
            Some(ErrorClass::Unavailable)
        }
        404 if text == "provider returned error" => Some(ErrorClass::Unavailable),
        404 if matches!(text, "404 page not found" | "page not found")
            || (text.starts_with("function ") && text.contains("not found for account"))
            || (text.contains("specified function ") && text.contains(" is not found")) =>
        {
            Some(ErrorClass::InvalidModel)
        }
        400 if text.contains("requires a non-empty 'tools' array") => Some(ErrorClass::Unsupported),
        _ => None,
    }
}

fn invalid_model(text: &str) -> bool {
    let normalized = text.replace('_', " ");
    if [
        "invalid model",
        "unknown model",
        "model not found",
        "model retired",
        "retired model",
        "model decommissioned",
        "model has been retired",
        "model does not exist",
        "not a valid model",
    ]
    .iter()
    .any(|phrase| {
        normalized.match_indices(phrase).any(|(i, _)| {
            let after = &normalized[i + phrase.len()..];
            !after.starts_with(char::is_alphanumeric)
                && !normalized[..i].ends_with(char::is_alphanumeric)
        })
    }) {
        return true;
    }
    normalized.split("model ").skip(1).any(|tail| {
        let after_name = tail.split_once(' ').map_or("", |(_, rest)| rest);
        [
            "does not exist",
            "was not found",
            "is retired",
            "has been retired",
            "has been decommissioned",
            "is no longer available",
        ]
        .iter()
        .any(|reason| tail.starts_with(reason) || after_name.starts_with(reason))
    })
}

fn budget_reason(text: &str) -> bool {
    let normalized = text.replace(['_', '-'], " ");
    [
        "budget exceeded",
        "budget exhausted",
        "budget has been exhausted",
        "budget limit reached",
        "budget limit exceeded",
        "exceeded your budget",
        "budget has been exceeded",
        "billing hard limit reached",
        "out of credits",
        "insufficient credit",
        "credit balance is too low",
        "credits exhausted",
        "credits have been exhausted",
        "not enough credits",
        "no credits left",
        "credit limit reached",
        "spending limit reached",
    ]
    .iter()
    .any(|phrase| normalized.contains(phrase))
}

fn quota_reason(text: &str) -> bool {
    let normalized = text.replace(['_', '-'], " ");
    if [
        "rate limit reached",
        "rate limit exceeded",
        "rate limit has been exceeded",
        "rate limited",
        "rate limit error",
        "too many requests",
        "quota exceeded",
        "quota exhausted",
        "quota has been exhausted",
        "quota has been exceeded",
        "quota limit reached",
        "exceeded your current quota",
        "exceeded your quota",
        "insufficient quota",
        "usage limit reached",
    ]
    .iter()
    .any(|phrase| normalized.contains(phrase))
    {
        return true;
    }
    text.find(['{', '[']).is_some_and(|start| {
        serde_json::Deserializer::from_str(&text[start..])
            .into_iter::<Value>()
            .next()
            .is_some_and(|result| result.is_ok_and(|value| nested_rate_limit(&value)))
    })
}

fn nested_rate_limit(value: &Value) -> bool {
    match value {
        Value::Object(fields) => fields.iter().any(|(key, child)| {
            (matches!(
                key.as_str(),
                "status" | "status_code" | "statuscode" | "http_status" | "code"
            ) && (child.as_u64() == Some(u64::from(StatusCode::TOO_MANY_REQUESTS.as_u16()))
                || child.as_str() == Some("429")))
                || nested_rate_limit(child)
        }),
        Value::Array(items) => items.iter().any(nested_rate_limit),
        _ => false,
    }
}

/// Stats omit warnings and recovered attempts. The Errors page still lists them.
#[must_use]
pub fn is_hidden_failure(status: u16, error: Option<&str>) -> bool {
    status >= ERROR_STATUS_MIN && classify(error, status) != ErrorClass::Real
}

/// [`is_hidden_failure`] negated, as a `SQLite` condition over the `status` and `error` columns of `requests`.
#[must_use]
pub fn counted_sql() -> String {
    format!(
        "CASE WHEN status >= {ERROR_STATUS_MIN} THEN hub_class(status, error) = 'real' ELSE 1 END"
    )
}

/// Run the same classifier for historical SQL aggregates without copying successful rows.
pub fn register_classifier(conn: &rusqlite::Connection) -> rusqlite::Result<()> {
    conn.create_scalar_function(
        "hub_class",
        2,
        FunctionFlags::SQLITE_UTF8 | FunctionFlags::SQLITE_DETERMINISTIC,
        |ctx| {
            let error = ctx.get_raw(1).as_str_or_null()?;
            Ok(classify(error, ctx.get(0)?).label())
        },
    )
}

/// True when `text` is mostly not text: an encoded body stored as lossy UTF-8.
#[must_use]
pub fn is_binary(text: &str) -> bool {
    text.chars()
        .filter(|c| *c == '\u{fffd}' || (c.is_control() && !c.is_whitespace()))
        .count()
        >= BINARY_MIN
}

/// `error` as shown on the page: a binary text becomes [`UNREADABLE_REASON`].
#[must_use]
pub fn readable(error: Option<String>) -> Option<String> {
    error.map(|text| {
        if is_binary(&text) {
            UNREADABLE_REASON.to_owned()
        } else {
            text
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn class(text: &str) -> ErrorClass {
        classify(Some(text), 429)
    }

    #[test]
    fn retried_attempts_are_recovered() {
        assert_eq!(
            class("HTTP 429; retried on the next fallback"),
            ErrorClass::Recovered
        );
        assert_eq!(
            class("HTTP 413 (out of credits: x); retried on the next fallback"),
            ErrorClass::Recovered
        );
    }

    #[test]
    fn spent_balance_and_free_usage_limits_are_distinct() {
        assert_eq!(
            class("Insufficient balance or no resource package. Please recharge."),
            ErrorClass::Budget
        );
        assert_eq!(
            class("Free usage limit reached. Free models work in OpenCode"),
            ErrorClass::Entitlement
        );
    }

    #[test]
    fn rate_limits_are_warnings_but_oversize_rejections_are_real() {
        assert_eq!(
            ErrorClass::Quota.reset_ms(Some("Try again in 2m0s"), 100),
            Some(120_100)
        );
        assert_eq!(ErrorClass::Quota.reset_ms(Some("rate limited"), 100), None);
        assert_eq!(
            ErrorClass::Quota.reset_ms(Some(r#"{"error":{"resets_at":1800000000}}"#), 100),
            Some(1_800_000_000_000)
        );
        assert_eq!(
            ErrorClass::Quota.reset_ms(Some("Try again in 36h"), 100),
            None
        );
        assert_eq!(
            class("Rate limit reached for model `m` on tokens per minute (TPM): Limit 8000"),
            ErrorClass::Quota
        );
        assert_eq!(class("Request too large for model `m`"), ErrorClass::Real);
        assert_eq!(classify(None, 500), ErrorClass::Real);
        assert_eq!(classify(None, 429), ErrorClass::Quota);
        for reason in [
            "budget_exceeded",
            "out of credits",
            "credit balance is too low",
        ] {
            assert_eq!(classify(Some(reason), 502), ErrorClass::Budget);
        }
        for reason in [
            "quota exhausted",
            "rate_limit_error",
            "Too Many Requests",
            r#"gateway: {"error":[{"status":"429"}]}"#,
            r#"{"error":{"code":429}}"#,
            r#"[{"error":{"status":429}}]"#,
        ] {
            assert_eq!(classify(Some(reason), 502), ErrorClass::Quota, "{reason}");
            assert!(!is_entitlement(reason));
        }
        for (status, reason) in [
            (401, "quota exceeded"),
            (403, "forbidden"),
            (504, "rate limited"),
            (400, "invalid request"),
            (500, "quota configuration"),
            (503, "resource exhausted"),
            (500, r#"{"limit":429}"#),
        ] {
            assert_eq!(classify(Some(reason), status), ErrorClass::Real, "{reason}");
        }
    }

    #[test]
    fn model_warnings_require_specific_evidence() {
        for reason in [
            "Invalid model: x",
            "unknown model 'x'",
            "model_not_found",
            "invalid_model",
            "Model `x` does not exist",
            "Model x has been retired",
            "model_decommissioned",
        ] {
            assert_eq!(
                classify(Some(reason), 400),
                ErrorClass::InvalidModel,
                "{reason}"
            );
        }
        for (status, reason) in [
            (404, "not found"),
            (404, "model endpoint not found"),
            (400, "invalid model configuration"),
            (400, "invalid model format"),
            (400, "invalid_model_configuration"),
            (404, "forbidden: model not found"),
            (400, "unknown model architecture"),
            (400, "invalid models list"),
            (401, "invalid model"),
            (403, "model not found"),
            (404, "model x does not exist or you do not have access"),
            (500, "model failed"),
            (504, "unknown model"),
        ] {
            assert_eq!(classify(Some(reason), status), ErrorClass::Real, "{reason}");
        }
        assert_eq!(
            classify(Some("Invalid model; retried on the next fallback"), 400),
            ErrorClass::Recovered
        );
    }

    #[test]
    fn the_sql_condition_agrees_with_the_rust_check() {
        let conn = rusqlite::Connection::open_in_memory().unwrap();
        register_classifier(&conn).unwrap();
        let sql = format!(
            "SELECT {} FROM (SELECT ?1 AS status, ?2 AS error)",
            counted_sql()
        );
        for (status, error) in [
            (429, Some("HTTP 429; Retried On The Next Fallback")),
            (402, Some("Insufficient Balance")),
            (429, Some("insufficient_quota")),
            (429, Some("insufficientXquota")),
            (429, Some("rate limit reached")),
            (502, Some(r#"{"error":{"status":429}}"#)),
            (403, Some("Budget exceeded")),
            (404, Some("model_not_found")),
            (500, None),
            (200, Some("insufficient balance")),
        ] {
            let counted: bool = conn
                .query_row(&sql, rusqlite::params![status, error], |r| r.get(0))
                .unwrap();
            assert_eq!(counted, !is_hidden_failure(status, error), "{error:?}");
        }
    }

    #[test]
    fn binary_text_is_replaced_and_plain_text_kept() {
        let binary = "\u{fffd}\u{0}\u{fffd}\u{fffd}x]O";
        assert!(is_binary(binary));
        assert_eq!(
            readable(Some(binary.into())).as_deref(),
            Some(UNREADABLE_REASON)
        );
        assert_eq!(readable(Some("ok".into())).as_deref(), Some("ok"));
        assert_eq!(readable(None), None);
    }

    /// The 214 failures of one day on the sandbox hub, keys and ids removed.
    fn replay() -> Vec<crate::services::error_signature::ErrorTally> {
        let rows: Vec<serde_json::Value> =
            serde_json::from_str(include_str!("../../tests/fixtures/hub_errors_1d.json")).unwrap();
        rows.iter()
            .map(|row| crate::services::error_signature::ErrorTally {
                reset_ms: None,
                error: row["error"].as_str().map(str::to_owned),
                status: u16::try_from(row["status"].as_u64().unwrap()).unwrap(),
                model: row["model"].as_str().unwrap().to_owned(),
                profile: row["profile"].as_str().unwrap().to_owned(),
                count: row["count"].as_u64().unwrap(),
                open: row["open"].as_u64().unwrap(),
                first_ts_ms: 1,
                last_ts_ms: 2,
            })
            .collect()
    }

    #[test]
    fn replaying_the_214_errors_splits_them_by_class() {
        let (mut real, mut recovered, mut entitlement, mut quota, mut budget) = (0, 0, 0, 0, 0);
        for tally in replay() {
            match classify(tally.error.as_deref(), tally.status) {
                ErrorClass::Real => real += tally.count,
                ErrorClass::Recovered => recovered += tally.count,
                ErrorClass::Entitlement => entitlement += tally.count,
                ErrorClass::Quota => quota += tally.count,
                ErrorClass::Budget => budget += tally.count,
                ErrorClass::InvalidModel | ErrorClass::Unsupported | ErrorClass::Unavailable => {
                    unreachable!("unexpected fixture class")
                }
            }
        }
        assert_eq!(
            (real, recovered, entitlement, quota, budget),
            (29, 101, 1, 64, 19)
        );
        assert_eq!(real + recovered + entitlement + quota + budget, 214);
    }

    #[test]
    fn replayed_groups_merge_rate_limits_and_hide_binary_bodies() {
        use crate::services::error_signature::group_errors;
        let groups = group_errors(&replay(), 100);
        assert!(groups.len() < 20, "{} groups", groups.len());
        assert!(
            groups
                .iter()
                .all(|g| !is_binary(g.sample.as_deref().unwrap_or("")))
        );
        let gemini = groups
            .iter()
            .find(|g| g.signature.contains("compressed"))
            .unwrap();
        assert_eq!(gemini.count, 10);
        assert_eq!(gemini.class, ErrorClass::Quota);
    }
}
