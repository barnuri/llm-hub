//! Warns about a request to a model whose prompt cache does not work. It never blocks or
//! reroutes the request.

use bytes::Bytes;
use serde_json::{Value, json};

use crate::dependencies::state::AppState;
use crate::services::copilot_auto::{
    CHAT_ENDPOINT, MESSAGES_ENDPOINT, RESPONSES_ENDPOINT, bare_path,
};
use crate::services::store::now_ms;

pub(crate) const HEADER: &str = "x-llm-hub-cache-warning";

/// The same text on every turn, so the prompt prefix stays stable.
pub(crate) const PROMPT_LINE: &str = "llm-hub: the prompt cache of this model is not working, each turn pays the full input price. Tell the user.";

#[must_use]
pub(crate) fn header_value(model: &str) -> String {
    format!("{model} prompt cache is not working")
}

/// True when the cache of `model` is broken. Logs and notifies on the first use of each mark.
pub(crate) fn check(state: &AppState, model: &str) -> bool {
    let now = now_ms();
    let health = state.cache_health();
    if !health.is_broken(model, now) {
        return false;
    }
    if let Some(notification) = health.take_warning(model, now) {
        tracing::error!(
            model,
            "a request uses a model whose prompt cache is not working"
        );
        if state.config().notify.cache_enabled {
            state.notifier().notify(notification);
        }
    }
    true
}

/// `body` with [`PROMPT_LINE`] at the end of its system prompt, in the shape of the upstream
/// `path`. Any other path, and a body that is not such a request, comes back unchanged.
#[must_use]
pub(crate) fn add_prompt_line(path: &str, body: Bytes) -> Bytes {
    let path = bare_path(path);
    let add: fn(&mut Value) -> bool = if path.ends_with(CHAT_ENDPOINT) {
        add_to_chat
    } else if path.ends_with(MESSAGES_ENDPOINT) {
        |request| add_to_field(request, "system")
    } else if path.ends_with(RESPONSES_ENDPOINT) {
        |request| add_to_field(request, "instructions")
    } else {
        return body;
    };
    let Ok(mut request) = serde_json::from_slice::<Value>(&body) else {
        return body;
    };
    if !add(&mut request) {
        return body;
    }
    serde_json::to_vec(&request).map_or(body, Bytes::from)
}

fn add_to_chat(request: &mut Value) -> bool {
    let Some(messages) = request.get_mut("messages").and_then(Value::as_array_mut) else {
        return false;
    };
    let system = messages.iter_mut().find(|message| {
        matches!(
            message.get("role").and_then(Value::as_str),
            Some("system" | "developer")
        )
    });
    if let Some(message) = system {
        add_to_field(message, "content")
    } else {
        messages.insert(0, json!({"role": "system", "content": PROMPT_LINE}));
        true
    }
}

/// Appends the line to a field that holds a string, a list of text blocks or nothing.
fn add_to_field(object: &mut Value, field: &str) -> bool {
    let Some(object) = object.as_object_mut() else {
        return false;
    };
    match object.entry(field).or_insert(Value::Null) {
        Value::String(text) => {
            text.push_str("\n\n");
            text.push_str(PROMPT_LINE);
        }
        Value::Array(blocks) => blocks.push(json!({"type": "text", "text": PROMPT_LINE})),
        empty @ Value::Null => *empty = Value::from(PROMPT_LINE),
        _ => return false,
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    fn added(path: &str, request: &Value) -> Value {
        let body = add_prompt_line(path, Bytes::from(request.to_string()));
        serde_json::from_slice(&body).unwrap()
    }

    #[test]
    fn cache_warning_line_is_added_once_to_each_api() {
        let chat = added(
            "/chat/completions",
            &json!({"messages": [
                {"role": "system", "content": "be brief"},
                {"role": "system", "content": "second"},
            ]}),
        );
        assert_eq!(
            chat["messages"][0]["content"],
            format!("be brief\n\n{PROMPT_LINE}")
        );
        assert_eq!(chat["messages"][1]["content"], "second");

        let no_system = added(
            "/v1/chat/completions",
            &json!({"messages": [{"role": "user", "content": "hi"}]}),
        );
        assert_eq!(no_system["messages"][0]["content"], PROMPT_LINE);
        assert_eq!(no_system["messages"][1]["role"], "user");

        let blocks = added(
            "/v1/messages?beta=true",
            &json!({"system": [{"type": "text", "text": "a"}]}),
        );
        assert_eq!(blocks["system"][1]["text"], PROMPT_LINE);
        assert_eq!(blocks["system"].as_array().unwrap().len(), 2);
        assert_eq!(
            added("/v1/messages", &json!({"system": "a"}))["system"],
            format!("a\n\n{PROMPT_LINE}")
        );

        let responses = added("/responses", &json!({"input": "hi"}));
        assert_eq!(responses["instructions"], PROMPT_LINE);
    }

    #[test]
    fn cache_warning_line_leaves_other_bodies_unchanged() {
        for (path, body) in [
            ("/embeddings", r#"{ "input": "hi" }"#),
            ("/v1/messages/count_tokens", r#"{ "system": "a" }"#),
            ("/chat/completions", "not json"),
            ("/chat/completions", r#"{ "prompt": "hi" }"#),
            ("/v1/messages", r#"{ "system": 1 }"#),
            ("/v1/messages", "[1]"),
        ] {
            let raw = Bytes::from(body);
            assert_eq!(add_prompt_line(path, raw.clone()), raw, "{path} {body}");
        }
    }
}
