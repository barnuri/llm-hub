//! Whole-body image detection for the request shapes that can carry an image:
//! Anthropic `messages`, `OpenAI` `chat/completions` and `OpenAI` `responses`.

use serde_json::Value;

/// Which request body shape a path carries.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum BodyShape {
    ChatCompletions,
    Responses,
    AnthropicMessages,
}

impl BodyShape {
    pub(crate) fn from_path(path: &str) -> Option<BodyShape> {
        let path = path.trim_end_matches('/');
        if path.ends_with("chat/completions") {
            Some(BodyShape::ChatCompletions)
        } else if path.ends_with("responses") {
            Some(BodyShape::Responses)
        } else if path.ends_with("messages") {
            Some(BodyShape::AnthropicMessages)
        } else {
            None
        }
    }
}

/// Whether the request body holds an image part anywhere in its messages or input: the latest
/// turn, earlier turns, and tool results at any depth. A path with no known shape has no image.
#[must_use]
pub(crate) fn request_has_image(path: &str, body: &Value) -> bool {
    let Some(shape) = BodyShape::from_path(path) else {
        return false;
    };
    let (key, image_type) = match shape {
        BodyShape::ChatCompletions => ("messages", "image_url"),
        BodyShape::Responses => ("input", "input_image"),
        BodyShape::AnthropicMessages => ("messages", "image"),
    };
    let Some(Value::Array(items)) = body.get(key) else {
        return false;
    };
    items.iter().any(|item| holds_part(item, image_type))
}

/// Whether `value` is an `image_type` part or holds one at any depth. Strings and numbers hold
/// no parts, so encoded image data is never scanned.
fn holds_part(value: &Value, image_type: &str) -> bool {
    if part_type(value) == Some(image_type) {
        return true;
    }
    match value {
        Value::Array(items) => items.iter().any(|item| holds_part(item, image_type)),
        Value::Object(fields) => fields.values().any(|field| holds_part(field, image_type)),
        _ => false,
    }
}

fn part_type(part: &Value) -> Option<&str> {
    part.get("type").and_then(Value::as_str)
}

/// Bytes occupied by encoded image payloads and the count of supported image parts.
#[derive(Debug, Default, PartialEq, Eq)]
pub(crate) struct ImageEstimate {
    pub(crate) payload_bytes: usize,
    pub(crate) count: usize,
}

/// Measures supported image payloads anywhere in the request body. The path selects the image
/// shape, while recursive traversal includes history and nested tool results.
#[must_use]
pub(crate) fn image_estimate(path: &str, body: &Value) -> ImageEstimate {
    let Some(shape) = BodyShape::from_path(path) else {
        return ImageEstimate::default();
    };
    let (key, image_type) = match shape {
        BodyShape::ChatCompletions => ("messages", "image_url"),
        BodyShape::Responses => ("input", "input_image"),
        BodyShape::AnthropicMessages => ("messages", "image"),
    };
    let Some(items) = body.get(key).and_then(Value::as_array) else {
        return ImageEstimate::default();
    };
    let mut estimate = ImageEstimate::default();
    for item in items {
        measure_parts(item, shape, image_type, &mut estimate);
    }
    estimate
}

fn measure_parts(value: &Value, shape: BodyShape, image_type: &str, estimate: &mut ImageEstimate) {
    if part_type(value) == Some(image_type) {
        if let Some(payload) = image_payload_bytes(value, shape) {
            estimate.payload_bytes = estimate.payload_bytes.saturating_add(payload);
            estimate.count = estimate.count.saturating_add(1);
        }
        return;
    }
    match value {
        Value::Array(items) => {
            for item in items {
                measure_parts(item, shape, image_type, estimate);
            }
        }
        Value::Object(fields) => {
            for field in fields.values() {
                measure_parts(field, shape, image_type, estimate);
            }
        }
        _ => {}
    }
}

fn image_payload_bytes(part: &Value, shape: BodyShape) -> Option<usize> {
    match shape {
        BodyShape::ChatCompletions => part
            .pointer("/image_url/url")
            .and_then(Value::as_str)
            .and_then(data_uri_payload_len),
        BodyShape::Responses => part
            .get("image_url")
            .and_then(Value::as_str)
            .and_then(data_uri_payload_len),
        BodyShape::AnthropicMessages => {
            let source = part.get("source")?;
            (source.get("type").and_then(Value::as_str) == Some("base64"))
                .then(|| source.get("data").and_then(Value::as_str).map(str::len))
                .flatten()
        }
    }
}

fn data_uri_payload_len(url: &str) -> Option<usize> {
    let (_, data) = url.split_once(',')?;
    url.starts_with("data:image/")
        .then(|| url[..url.len().saturating_sub(data.len())].contains(";base64"))
        .filter(|is_base64| *is_base64)
        .map(|_| data.len())
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    const CHAT: &str = "/v1/chat/completions";
    const RESPONSES: &str = "/v1/responses";
    const MESSAGES: &str = "/v1/messages";

    #[test]
    fn image_in_an_earlier_turn_counts_for_anthropic_messages() {
        let body = json!({"messages": [
            {"role": "user", "content": [
                {"type": "image", "source": {"type": "base64", "data": "AAAA"}},
                {"type": "text", "text": "what is this"}
            ]},
            {"role": "assistant", "content": [{"type": "text", "text": "a cat"}]},
            {"role": "user", "content": "and the next one?"}
        ]});

        assert!(request_has_image(MESSAGES, &body));
    }

    #[test]
    fn image_in_an_earlier_turn_counts_for_openai_chat() {
        let body = json!({"messages": [
            {"role": "user", "content": [
                {"type": "text", "text": "what is this"},
                {"type": "image_url", "image_url": {"url": "data:image/png;base64,AAAA"}}
            ]},
            {"role": "assistant", "content": "a cat"},
            {"role": "user", "content": "and the next one?"}
        ]});

        assert!(request_has_image(CHAT, &body));
    }

    #[test]
    fn image_inside_an_anthropic_tool_result_counts() {
        let body = json!({"messages": [
            {"role": "user", "content": "screenshot the page"},
            {"role": "assistant", "content": [{"type": "tool_use", "id": "t1", "name": "shot"}]},
            {"role": "user", "content": [{
                "type": "tool_result",
                "tool_use_id": "t1",
                "content": [{"type": "image", "source": {"type": "base64", "data": "AAAA"}}]
            }]}
        ]});

        assert!(request_has_image(MESSAGES, &body));
    }

    #[test]
    fn image_inside_an_openai_tool_message_counts() {
        let body = json!({"messages": [
            {"role": "user", "content": "screenshot the page"},
            {"role": "assistant", "tool_calls": [{"id": "c1"}]},
            {"role": "tool", "tool_call_id": "c1", "content": [
                {"type": "image_url", "image_url": {"url": "data:image/png;base64,AAAA"}}
            ]}
        ]});

        assert!(request_has_image(CHAT, &body));
    }

    #[test]
    fn image_inside_a_responses_function_call_output_counts() {
        let body = json!({"input": [
            {"type": "message", "role": "user", "content": [{"type": "input_text", "text": "go"}]},
            {"type": "function_call", "call_id": "c1", "name": "shot"},
            {"type": "function_call_output", "call_id": "c1", "output": [
                {"type": "input_image", "image_url": "data:image/png;base64,AAAA"}
            ]}
        ]});

        assert!(request_has_image(RESPONSES, &body));
    }

    #[test]
    fn estimates_base64_image_payloads_across_supported_shapes() {
        let chat = json!({"messages": [{"role": "user", "content": [
            {"type": "image_url", "image_url": {"url": "data:image/png;base64,AAAA"}}
        ]}]});
        let responses = json!({"input": [{"type": "function_call_output", "output": [
            {"type": "input_image", "image_url": "data:image/png;base64,BBBB"}
        ]}]});
        let anthropic = json!({"messages": [{"role": "user", "content": [{
            "type": "tool_result", "content": [
                {"type": "image", "source": {"type": "base64", "data": "CCCC"}}
            ]
        }]}]});

        assert_eq!(
            image_estimate(CHAT, &chat),
            ImageEstimate {
                payload_bytes: 4,
                count: 1
            }
        );
        assert_eq!(
            image_estimate(RESPONSES, &responses),
            ImageEstimate {
                payload_bytes: 4,
                count: 1
            }
        );
        assert_eq!(
            image_estimate(MESSAGES, &anthropic),
            ImageEstimate {
                payload_bytes: 4,
                count: 1
            }
        );
    }

    #[test]
    fn text_only_body_has_no_image() {
        let body = json!({"messages": [
            {"role": "user", "content": [{"type": "text", "text": "hello"}]},
            {"role": "assistant", "content": "hi"},
            {"role": "user", "content": [
                {"type": "tool_result", "tool_use_id": "t1", "content": "ok"}
            ]}
        ]});

        assert!(!request_has_image(MESSAGES, &body));
        assert!(!request_has_image(CHAT, &body));
    }

    #[test]
    fn image_type_inside_a_string_is_not_a_part() {
        let body = json!({"messages": [
            {"role": "user", "content": "the part is {\"type\": \"image\"}"}
        ]});

        assert!(!request_has_image(MESSAGES, &body));
    }

    #[test]
    fn image_part_under_another_shape_is_ignored() {
        let body = json!({"messages": [
            {"role": "user", "content": [{"type": "input_image", "image_url": "x"}]}
        ]});

        assert!(!request_has_image(CHAT, &body));
    }

    #[test]
    fn unknown_path_has_no_image() {
        let body = json!({"messages": [
            {"role": "user", "content": [{"type": "image", "source": {}}]}
        ]});

        assert!(!request_has_image("/v1/embeddings", &body));
    }
}
