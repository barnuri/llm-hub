//! Message fields a provider refuses, learned from its own 400 replies. opencode echoes
//! `reasoning_details` in assistant messages, and a provider that never produced it answers
//! "property `reasoning_details` is unsupported". The field is dropped and the request sent again.

use dashmap::DashSet;
use serde_json::Value;

/// The refused message fields per `<profile>/<model>`, held in memory.
#[derive(Debug, Default)]
pub struct MessageFields {
    refused: DashSet<String>,
}

impl MessageFields {
    /// The message property a 400 body says is unsupported. Only a plain field name is accepted.
    #[must_use]
    pub fn refused_property(body: &str) -> Option<String> {
        let lower = body.to_lowercase();
        let at = lower.find("property '")? + "property '".len();
        let name: String = lower[at..].chars().take_while(|c| *c != '\'').collect();
        let plain = !name.is_empty() && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_');
        (plain && lower[at + name.len()..].contains("unsupported")).then_some(name)
    }

    /// Removes `field` from every message. Returns whether any message had it.
    pub fn strip(body: &mut Value, field: &str) -> bool {
        let Some(messages) = body.get_mut("messages").and_then(Value::as_array_mut) else {
            return false;
        };
        let mut changed = false;
        for message in messages {
            changed |= message
                .as_object_mut()
                .is_some_and(|object| object.remove(field).is_some());
        }
        changed
    }

    /// Whether a 400 body says a function call lacks its Gemini `thought_signature`. opencode drops
    /// the signature when an earlier turn came from another model, as free/auto fallbacks do.
    #[must_use]
    pub fn needs_thought_signature(body: &str) -> bool {
        body.contains("thought_signature")
    }

    /// Gives every assistant tool call without a signature Google's documented skip value.
    /// Returns whether any call changed.
    pub fn add_thought_signature(body: &mut Value) -> bool {
        let Some(messages) = body.get_mut("messages").and_then(Value::as_array_mut) else {
            return false;
        };
        let mut changed = false;
        for call in messages
            .iter_mut()
            .filter_map(|message| message.get_mut("tool_calls").and_then(Value::as_array_mut))
            .flatten()
        {
            let Some(call) = call.as_object_mut() else {
                continue;
            };
            if call.contains_key("extra_content") {
                continue;
            }
            call.insert(
                "extra_content".to_owned(),
                serde_json::json!({"google": {"thought_signature": "skip_thought_signature_validator"}}),
            );
            changed = true;
        }
        changed
    }

    /// Removes the reasoning replay fields (`reasoning_opaque`, `reasoning_details`, `reasoning_text`,
    /// `reasoning_content`, `reasoning`) of
    /// every assistant message. Text and tool calls stay. Returns whether any field was removed.
    pub fn strip_reasoning(body: &mut Value) -> bool {
        let Some(messages) = body.get_mut("messages").and_then(Value::as_array_mut) else {
            return false;
        };
        let mut removed = false;
        for message in messages
            .iter_mut()
            .filter_map(Value::as_object_mut)
            .filter(|message| message.get("role").and_then(Value::as_str) == Some("assistant"))
        {
            for key in [
                "reasoning_opaque",
                "reasoning_details",
                "reasoning_text",
                "reasoning_content",
                "reasoning",
            ] {
                removed |= message.remove(key).is_some();
            }
        }
        removed
    }

    /// Remembers that `model` on `profile` refuses `field`.
    pub fn learn(&self, profile: &str, model: &str, field: &str) {
        if self.refused.insert(format!("{profile}/{model}/{field}")) {
            tracing::info!(
                "profile {profile}: model {model} refuses message field {field}; it is dropped"
            );
        }
    }

    /// The fields learned for `model` on `profile`.
    #[must_use]
    pub fn learned(&self, profile: &str, model: &str) -> Vec<String> {
        let prefix = format!("{profile}/{model}/");
        self.refused
            .iter()
            .filter_map(|key| key.strip_prefix(&prefix).map(str::to_owned))
            .collect()
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn strip_reasoning_touches_assistant_messages_only() {
        let mut body = serde_json::json!({"messages": [
            {"role": "user", "content": "a", "reasoning_text": "u"},
            {"role": "tool", "content": "b", "reasoning_opaque": "t"}
        ]});
        let before = body.clone();
        assert!(!super::MessageFields::strip_reasoning(&mut body));
        assert_eq!(body, before);
        let mut body = serde_json::json!({"messages": [
            {"role": "user", "reasoning_text": "u"},
            {"role": "assistant", "reasoning_text": "a", "content": "x"}
        ]});
        assert!(super::MessageFields::strip_reasoning(&mut body));
        assert_eq!(body["messages"][0]["reasoning_text"], "u");
        assert!(body["messages"][1].get("reasoning_text").is_none());
    }

    #[test]
    fn signature_is_added_once_to_calls_without_one() {
        let mut body = serde_json::json!({"messages": [
            {"role": "user", "content": "a"},
            {"role": "assistant", "tool_calls": [
                {"id": "1", "type": "function", "function": {"name": "read", "arguments": "{}"}},
                {"id": "2", "extra_content": {"google": {"thought_signature": "real"}}}
            ]}
        ]});
        assert!(super::MessageFields::add_thought_signature(&mut body));
        assert_eq!(
            body["messages"][1]["tool_calls"][0]["extra_content"]["google"]["thought_signature"],
            "skip_thought_signature_validator"
        );
        assert_eq!(
            body["messages"][1]["tool_calls"][1]["extra_content"]["google"]["thought_signature"],
            "real"
        );
        assert!(!super::MessageFields::add_thought_signature(&mut body));
    }

    #[test]
    fn signature_error_is_recognised() {
        assert!(super::MessageFields::needs_thought_signature(
            "Function call is missing a thought_signature in functionCall parts"
        ));
        assert!(!super::MessageFields::needs_thought_signature(
            "rate limited"
        ));
    }

    use serde_json::json;

    use super::*;

    #[test]
    fn the_refused_property_is_read_from_a_cloudflare_message() {
        let body = r#"{"error":{"message":"'messages.2' : for 'role:assistant' the following must be satisfied[('messages.2' : property 'reasoning_details' is unsupported)]"}}"#;
        assert_eq!(
            MessageFields::refused_property(body).as_deref(),
            Some("reasoning_details")
        );
    }

    #[test]
    fn other_messages_name_no_property() {
        assert_eq!(MessageFields::refused_property("invalid api key"), None);
        assert_eq!(
            MessageFields::refused_property("property 'a.b' is unsupported"),
            None
        );
        assert_eq!(
            MessageFields::refused_property("property 'x' is fine"),
            None
        );
    }

    #[test]
    fn strip_removes_the_field_from_every_message() {
        let mut body = json!({"messages": [
            {"role": "user", "content": "hi"},
            {"role": "assistant", "content": "x", "reasoning_details": [1]},
        ]});
        assert!(MessageFields::strip(&mut body, "reasoning_details"));
        assert!(body["messages"][1].get("reasoning_details").is_none());
        assert!(!MessageFields::strip(&mut body, "reasoning_details"));
        assert!(!MessageFields::strip(&mut json!({}), "x"));
    }

    #[test]
    fn learned_fields_are_per_model() {
        let fields = MessageFields::default();
        fields.learn("cf", "m", "reasoning_details");
        fields.learn("cf", "m", "reasoning_details");
        assert_eq!(fields.learned("cf", "m"), vec!["reasoning_details"]);
        assert!(fields.learned("cf", "other").is_empty());
    }
}
