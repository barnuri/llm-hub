//! The output-token cap each model accepts: learned from its own 400 replies, then applied to
//! later requests so a client that asks for more (opencode asks for 32000) is not refused.

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicU64, Ordering};

use dashmap::DashMap;
use serde_json::Value;

/// Request fields that cap the reply length, on chat-completions, messages and responses bodies.
const CAP_FIELDS: [&str; 3] = ["max_tokens", "max_completion_tokens", "max_output_tokens"];

/// Lowercase phrases that precede the limit in a token-limit 400, most specific first.
const LIMIT_MARKERS: [&str; 7] = [
    "must be <=",
    "must be less than or equal to",
    "must be at most",
    "max_model_len=",
    "max_model_len is",
    "maximum context length is",
    "context length of",
];

/// The caps the hub learned and what it did about them, counted for the free status.
#[derive(Debug, Default)]
pub struct OutputCaps {
    learned: DashMap<String, u64>,
    clamped: AtomicU64,
    retried: AtomicU64,
    fell_back: AtomicU64,
}

impl OutputCaps {
    /// Reads the token limit a 400 message names. `None` when it is not about a token limit.
    #[must_use]
    pub fn limit_from_message(message: &str) -> Option<u64> {
        let lower = message.to_lowercase();
        if !(lower.contains("max_tokens")
            || lower.contains("max_completion_tokens")
            || lower.contains("max_model_len")
            || lower.contains("context length")
            || lower.contains("context_length"))
        {
            return None;
        }
        LIMIT_MARKERS.iter().find_map(|marker| {
            let start = lower.find(marker)? + marker.len();
            let digits: String = lower[start..]
                .chars()
                .skip_while(|c| !c.is_ascii_digit())
                .take_while(|c| c.is_ascii_digit() || *c == ',')
                .filter(char::is_ascii_digit)
                .collect();
            digits.parse().ok().filter(|limit| *limit > 0)
        })
    }

    /// Whether a 400 message is about a token or context limit, whether or not it names one.
    #[must_use]
    pub fn is_limit_message(message: &str) -> bool {
        let lower = message.to_lowercase();
        ((lower.contains("max_completion_tokens") || lower.contains("max_tokens"))
            && (lower.contains("must be")
                || lower.contains("cannot be greater")
                || lower.contains("too large")))
            || lower.contains("max_model_len")
            || lower.contains("maximum context length")
            || lower.contains("context_length_exceeded")
            || lower.contains("reduce the length of the messages")
    }

    /// Lowers every cap field above `limit` to it. Returns whether the body changed.
    pub fn clamp(body: &mut Value, limit: u64) -> bool {
        let mut changed = false;
        for field in CAP_FIELDS {
            let Some(slot) = body.get_mut(field) else {
                continue;
            };
            if slot.as_u64().is_some_and(|asked| asked > limit) {
                *slot = Value::from(limit);
                changed = true;
            }
        }
        changed
    }

    /// Remembers that `model` on `profile` accepts at most `limit` output tokens.
    pub fn learn(&self, profile: &str, model: &str, limit: u64) {
        let known = *self
            .learned
            .entry(format!("{profile}/{model}"))
            .and_modify(|known| *known = (*known).min(limit))
            .or_insert(limit);
        tracing::info!(
            "profile {profile}: model {model} accepts at most {known} output tokens; requests are clamped"
        );
    }

    /// The learned cap of `model` on `profile`.
    #[must_use]
    pub fn learned(&self, profile: &str, model: &str) -> Option<u64> {
        self.learned
            .get(&format!("{profile}/{model}"))
            .map(|limit| *limit)
    }

    /// A request was lowered to a known cap before it was sent.
    pub fn count_clamped(&self) {
        self.clamped.fetch_add(1, Ordering::Relaxed);
    }

    /// A rejected request was sent again once with the cap the error named.
    pub fn count_retried(&self) {
        self.retried.fetch_add(1, Ordering::Relaxed);
    }

    /// A token-limit 400 moved the request to the next model of the chain.
    pub fn count_fell_back(&self) {
        self.fell_back.fetch_add(1, Ordering::Relaxed);
    }

    /// The routing outcome counts and learned caps, for the free status.
    #[must_use]
    pub fn report(&self) -> Value {
        let learned: BTreeMap<String, u64> = self
            .learned
            .iter()
            .map(|entry| (entry.key().clone(), *entry.value()))
            .collect();
        serde_json::json!({
            "clamped": self.clamped.load(Ordering::Relaxed),
            "retried": self.retried.load(Ordering::Relaxed),
            "fell_back": self.fell_back.load(Ordering::Relaxed),
            "learned": learned,
        })
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn limit_is_read_from_a_vllm_context_message() {
        let message = "max_completion_tokens=32000 cannot be greater than max_model_len=24000";
        assert_eq!(OutputCaps::limit_from_message(message), Some(24000));
    }

    #[test]
    fn limit_is_read_from_a_groq_message() {
        let message =
            "`max_completion_tokens` must be less than or equal to `16384`, the maximum value";
        assert_eq!(OutputCaps::limit_from_message(message), Some(16384));
    }

    #[test]
    fn limit_is_read_from_a_context_length_message() {
        let message =
            "This model's maximum context length is 8,192 tokens. However, you requested 40000";
        assert_eq!(OutputCaps::limit_from_message(message), Some(8192));
    }

    #[test]
    fn other_messages_name_no_limit() {
        assert_eq!(OutputCaps::limit_from_message("invalid api key"), None);
        assert_eq!(
            OutputCaps::limit_from_message("max_tokens is required"),
            None
        );
    }

    #[test]
    fn limit_messages_are_recognised() {
        assert!(OutputCaps::is_limit_message(
            "max_completion_tokens=32000 cannot be greater than max_model_len=24000"
        ));
        assert!(OutputCaps::is_limit_message("context_length_exceeded"));
        assert!(!OutputCaps::is_limit_message("model is loading"));
    }

    #[test]
    fn clamp_lowers_only_fields_above_the_limit() {
        let mut body = json!({"max_tokens": 32000, "max_completion_tokens": 100, "model": "m"});
        assert!(OutputCaps::clamp(&mut body, 16000));
        assert_eq!(body["max_tokens"], 16000);
        assert_eq!(body["max_completion_tokens"], 100);
        assert!(!OutputCaps::clamp(&mut body, 16000));
    }

    #[test]
    fn learning_keeps_the_lowest_cap_and_counts_outcomes() {
        let caps = OutputCaps::default();
        caps.learn("groq", "m", 16384);
        caps.learn("groq", "m", 20000);
        assert_eq!(caps.learned("groq", "m"), Some(16384));
        assert_eq!(caps.learned("groq", "other"), None);
        caps.count_clamped();
        caps.count_retried();
        caps.count_fell_back();
        let report = caps.report();
        assert_eq!(report["clamped"], 1);
        assert_eq!(report["retried"], 1);
        assert_eq!(report["fell_back"], 1);
        assert_eq!(report["learned"]["groq/m"], 16384);
    }
}
