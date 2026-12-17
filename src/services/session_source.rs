//! The caller's session id, from the first source that has one, so a harness that already sends a
//! session id in a common header or body field gets per-session rows with no hub change.
//!
//! Order: `x-llm-hub-session-id`, `x-claude-code-session-id` (the `/s/{session}/v1/` path is
//! written into the first when both are absent), then the generic headers in [`GENERIC_HEADERS`],
//! then the body fields in [`session_from_body`].

use std::borrow::Cow;

use axum::http::{HeaderMap, HeaderValue};
use serde_json::Value;
use sha2::{Digest, Sha256};

use crate::consts::HEADER_SESSION_ID;
use crate::utils::hex::to_hex;

/// Claude Code's own session header.
pub const HEADER_CLAUDE_CODE_SESSION_ID: &str = "x-claude-code-session-id";

/// The longest session id the hub keeps as sent. A longer one is hashed.
pub const SESSION_ID_MAX_LEN: usize = 128;

/// The longest raw value the hub hashes into a session id. A longer one is ignored.
const HASHED_MAX_LEN: usize = 4096;

/// Hex characters of the SHA-256 that stand for a value the hub cannot keep as sent.
const HASH_HEX_LEN: usize = 32;

/// Session headers that harnesses send on their own, in the order the hub reads them.
const GENERIC_HEADERS: [&str; 7] = [
    // opencode, Kilo, Crush, OpenRouter-style gateways.
    "x-session-id",
    "x-session-affinity",
    // opencode; Hermes towards an opencode relay.
    "x-opencode-session",
    // Codex CLI (`session-id`), pi and older Codex (`session_id`) on the Responses API.
    "session-id",
    "session_id",
    // Grok Build.
    "x-grok-session-id",
    "x-grok-conv-id",
];

/// Whether `value` is a session id the hub keeps as sent: `[A-Za-z0-9._-]{1,128}`.
pub fn valid(value: &[u8]) -> bool {
    (1..=SESSION_ID_MAX_LEN).contains(&value.len())
        && value
            .iter()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
}

/// `raw` as a session id: as sent when [`valid`], else `h-` and a SHA-256 prefix of it, so a
/// long or odd id still names one session. `None` for an empty or over-long value.
pub fn normalize(raw: &[u8]) -> Option<Cow<'_, str>> {
    if valid(raw) {
        return std::str::from_utf8(raw).ok().map(Cow::Borrowed);
    }
    let trimmed = raw.trim_ascii();
    if trimmed.is_empty() || trimmed.len() > HASHED_MAX_LEN {
        return None;
    }
    let digest = to_hex(&Sha256::digest(trimmed));
    Some(Cow::Owned(format!("h-{}", &digest[..HASH_HEX_LEN])))
}

/// The session the caller named on purpose: the hub's header, else Claude Code's.
pub fn explicit(headers: &HeaderMap) -> Option<String> {
    [HEADER_SESSION_ID, HEADER_CLAUDE_CODE_SESSION_ID]
        .into_iter()
        .find_map(|name| normalize(headers.get(name)?.as_bytes()))
        .map(Cow::into_owned)
}

/// The first generic session header.
fn from_generic_headers(headers: &HeaderMap) -> Option<Cow<'_, str>> {
    GENERIC_HEADERS
        .into_iter()
        .find_map(|name| normalize(headers.get(name)?.as_bytes()))
}

/// The session a parsed request body names: top-level `session_id`, then `prompt_cache_key`
/// (`OpenAI`), `metadata.session_id`, the session in Anthropic `metadata.user_id`, then `user`.
pub fn session_from_body(body: &Value) -> Option<Cow<'_, str>> {
    let metadata = body.get("metadata");
    text_field(body.get("session_id"))
        .or_else(|| text_field(body.get("prompt_cache_key")))
        .or_else(|| text_field(metadata.and_then(|m| m.get("session_id"))))
        .or_else(|| {
            metadata
                .and_then(|m| m.get("user_id"))
                .and_then(Value::as_str)
                .and_then(anthropic_user_id_session)
        })
        .or_else(|| text_field(body.get("user")))
}

fn text_field(value: Option<&Value>) -> Option<Cow<'_, str>> {
    normalize(value?.as_str()?.as_bytes())
}

/// The session part of an Anthropic `metadata.user_id`: Claude Code sends a JSON string with
/// `session_id`, older versions `user_<hash>_account_<id>_session_<uuid>`.
fn anthropic_user_id_session(user_id: &str) -> Option<Cow<'static, str>> {
    let session = if user_id.starts_with('{') {
        let parsed: Value = serde_json::from_str(user_id).ok()?;
        parsed.get("session_id")?.as_str()?.to_owned()
    } else {
        user_id.rsplit_once("_session_")?.1.to_owned()
    };
    normalize(session.as_bytes()).map(|id| Cow::Owned(id.into_owned()))
}

/// `headers` with `x-llm-hub-session-id` set to the first generic source, or `None` when the
/// caller already named a session or no source has one. Copies the headers only when it adds one.
pub fn with_fallback(headers: &HeaderMap, body: Option<&Value>) -> Option<HeaderMap> {
    if explicit(headers).is_some() {
        return None;
    }
    let session = from_generic_headers(headers).or_else(|| body.and_then(session_from_body))?;
    let value = HeaderValue::from_str(&session).ok()?;
    let mut changed = headers.clone();
    changed.insert(HEADER_SESSION_ID, value);
    Some(changed)
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    fn headers(pairs: &[(&'static str, &str)]) -> HeaderMap {
        let mut map = HeaderMap::new();
        for (name, value) in pairs {
            map.insert(*name, HeaderValue::from_str(value).unwrap());
        }
        map
    }

    fn fallback(pairs: &[(&'static str, &str)], body: Option<&Value>) -> Option<String> {
        with_fallback(&headers(pairs), body).map(|changed| {
            changed
                .get(HEADER_SESSION_ID)
                .unwrap()
                .to_str()
                .unwrap()
                .to_owned()
        })
    }

    #[test]
    fn valid_ids_are_kept_and_others_hashed_or_dropped() {
        assert_eq!(normalize(b"ses_abc.1-2").as_deref(), Some("ses_abc.1-2"));
        let max = "a".repeat(SESSION_ID_MAX_LEN);
        assert_eq!(normalize(max.as_bytes()).as_deref(), Some(max.as_str()));

        let long = "a".repeat(SESSION_ID_MAX_LEN + 1);
        let hashed = normalize(long.as_bytes()).unwrap();
        assert!(hashed.starts_with("h-") && hashed.len() == 2 + HASH_HEX_LEN);
        assert!(valid(hashed.as_bytes()));
        assert_eq!(normalize(long.as_bytes()), Some(hashed.clone()));
        let odd = normalize(b"qwen-code:ses 1").unwrap();
        assert!(valid(odd.as_bytes()));
        assert_ne!(odd, hashed);

        assert_eq!(normalize(b""), None);
        assert_eq!(normalize(b"   "), None);
        assert_eq!(normalize("x".repeat(HASHED_MAX_LEN + 1).as_bytes()), None);
    }

    #[test]
    fn hub_header_wins_over_claude_code_header() {
        let both = headers(&[
            (HEADER_CLAUDE_CODE_SESSION_ID, "cc-1"),
            (HEADER_SESSION_ID, "hub-1"),
        ]);
        assert_eq!(explicit(&both).as_deref(), Some("hub-1"));
        let claude = headers(&[(HEADER_CLAUDE_CODE_SESSION_ID, "cc-1")]);
        assert_eq!(explicit(&claude).as_deref(), Some("cc-1"));
        assert_eq!(explicit(&HeaderMap::new()), None);
    }

    #[test]
    fn explicit_session_leaves_the_headers_alone() {
        let body = json!({"prompt_cache_key": "body-1"});
        assert_eq!(
            fallback(
                &[(HEADER_SESSION_ID, "hub-1"), ("x-session-id", "g-1")],
                Some(&body)
            ),
            None
        );
        assert_eq!(
            fallback(&[(HEADER_CLAUDE_CODE_SESSION_ID, "cc-1")], Some(&body)),
            None
        );
    }

    #[test]
    fn each_generic_header_names_the_session() {
        for name in GENERIC_HEADERS {
            assert_eq!(
                fallback(&[(name, "ses-9")], None).as_deref(),
                Some("ses-9"),
                "{name}"
            );
        }
    }

    #[test]
    fn generic_headers_follow_their_order_and_skip_empty_values() {
        let pairs = [
            ("x-grok-session-id", ""),
            ("x-grok-conv-id", "conv-1"),
            ("session-id", "codex-1"),
            ("x-session-affinity", "aff-1"),
        ];
        assert_eq!(fallback(&pairs, None).as_deref(), Some("aff-1"));
        assert_eq!(fallback(&pairs[..2], None).as_deref(), Some("conv-1"));
    }

    #[test]
    fn a_generic_header_wins_over_the_body() {
        let body = json!({"prompt_cache_key": "body-1"});
        assert_eq!(
            fallback(&[("x-session-id", "hdr-1")], Some(&body)).as_deref(),
            Some("hdr-1")
        );
    }

    #[test]
    fn each_body_field_names_the_session() {
        for (body, expected) in [
            (json!({"session_id": "s-1"}), "s-1"),
            (json!({"prompt_cache_key": "pck-1"}), "pck-1"),
            (json!({"metadata": {"session_id": "meta-1"}}), "meta-1"),
            (
                json!({"metadata": {"user_id": "{\"device_id\":\"d\",\"session_id\":\"cc-uuid-1\"}"}}),
                "cc-uuid-1",
            ),
            (
                json!({"metadata": {"user_id": "user_abc_account_def_session_cc-uuid-2"}}),
                "cc-uuid-2",
            ),
            (json!({"user": "u-1"}), "u-1"),
        ] {
            assert_eq!(
                fallback(&[], Some(&body)).as_deref(),
                Some(expected),
                "{body}"
            );
        }
    }

    #[test]
    fn body_fields_follow_their_order() {
        let body = json!({
            "user": "u-1",
            "metadata": {"user_id": "user_a_session_cc-1", "session_id": "meta-1"},
            "prompt_cache_key": "pck-1",
        });
        assert_eq!(fallback(&[], Some(&body)).as_deref(), Some("pck-1"));
        let body = json!({"user": "u-1", "metadata": {"user_id": "user_a_session_cc-1"}});
        assert_eq!(fallback(&[], Some(&body)).as_deref(), Some("cc-1"));
        let body = json!({"session_id": "", "prompt_cache_key": "pck-2"});
        assert_eq!(fallback(&[], Some(&body)).as_deref(), Some("pck-2"));
    }

    #[test]
    fn unusable_body_values_give_no_session() {
        for body in [
            json!({}),
            json!({"prompt_cache_key": 7, "user": ""}),
            json!({"metadata": {"user_id": "plain-user-without-session"}}),
            json!({"metadata": {"user_id": "{not json"}}),
            json!({"metadata": "flat"}),
        ] {
            assert_eq!(fallback(&[], Some(&body)), None, "{body}");
        }
        assert_eq!(fallback(&[], None), None);
    }

    #[test]
    fn an_odd_body_value_is_hashed_into_a_valid_session() {
        let body = json!({"prompt_cache_key": "qwen-code:ses-1"});
        let session = fallback(&[], Some(&body)).unwrap();
        assert!(session.starts_with("h-") && valid(session.as_bytes()));
    }
}
