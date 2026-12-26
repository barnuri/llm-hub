//! Which failed rows the Errors page counts as errors the client saw.
//!
//! The hub computes classes when it reads errors, never on the request path.

use serde::Serialize;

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
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ErrorClass {
    /// The client saw this failure.
    Real,
    /// The hub retried the attempt on a fallback, so the client did not see it.
    Recovered,
    /// The key or model has no balance or plan. The hub cools it for hours; it is not a request error.
    Entitlement,
}

/// True when `message` says the key has no balance or plan, so retrying cannot help for hours.
#[must_use]
pub fn is_entitlement(message: &str) -> bool {
    let lower = message.to_ascii_lowercase();
    ENTITLEMENT_PHRASES.iter().any(|p| lower.contains(p))
}

/// The class of one failed row.
#[must_use]
pub fn classify(error: Option<&str>, _status: u16) -> ErrorClass {
    let Some(text) = error else {
        return ErrorClass::Real;
    };
    if text.to_ascii_lowercase().contains(FALLBACK_MARK) {
        ErrorClass::Recovered
    } else if is_entitlement(text) {
        ErrorClass::Entitlement
    } else {
        ErrorClass::Real
    }
}

/// True for a failed row the client did not see, so stats leave it out of every count.
/// The Errors page still lists it.
#[must_use]
pub fn is_hidden_failure(status: u16, error: Option<&str>) -> bool {
    status >= ERROR_STATUS_MIN && classify(error, status) != ErrorClass::Real
}

/// [`is_hidden_failure`] negated, as a `SQLite` condition over the `status` and `error` columns of `requests`.
#[must_use]
pub fn counted_sql() -> String {
    let hidden = std::iter::once(FALLBACK_MARK)
        .chain(ENTITLEMENT_PHRASES)
        .map(|phrase| format!("instr(lower(COALESCE(error, '')), '{phrase}') > 0"))
        .collect::<Vec<_>>()
        .join(" OR ");
    format!("NOT (status >= {ERROR_STATUS_MIN} AND ({hidden}))")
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
    fn missing_balance_and_spent_free_plans_are_entitlement() {
        assert_eq!(
            class("Insufficient balance or no resource package. Please recharge."),
            ErrorClass::Entitlement
        );
        assert_eq!(
            class("Free usage limit reached. Free models work in OpenCode"),
            ErrorClass::Entitlement
        );
    }

    #[test]
    fn rate_limits_and_oversize_rejections_the_client_saw_are_real() {
        assert_eq!(
            class("Rate limit reached for model `m` on tokens per minute (TPM): Limit 8000"),
            ErrorClass::Real
        );
        assert_eq!(class("Request too large for model `m`"), ErrorClass::Real);
        assert_eq!(classify(None, 500), ErrorClass::Real);
    }

    #[test]
    fn the_sql_condition_agrees_with_the_rust_check() {
        let conn = rusqlite::Connection::open_in_memory().unwrap();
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
        let (mut real, mut recovered, mut entitlement) = (0, 0, 0);
        for tally in replay() {
            match classify(tally.error.as_deref(), tally.status) {
                ErrorClass::Real => real += tally.count,
                ErrorClass::Recovered => recovered += tally.count,
                ErrorClass::Entitlement => entitlement += tally.count,
            }
        }
        assert_eq!((real, recovered, entitlement), (93, 101, 20));
        assert_eq!(real + recovered + entitlement, 214);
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
        assert_eq!(gemini.class, ErrorClass::Real);
    }
}
