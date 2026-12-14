use serde_json::Value;

use crate::ext::{AttemptCtx, Extension, Flow};

/// Upstreams that read `reasoning_details` back on an assistant message.
const KEEPS: [&str; 2] = ["openrouter", "kilo"];

/// Removes `reasoning_details` from the assistant messages sent to an upstream that rejects the
/// property (Groq answers 400 "property `reasoning_details` is unsupported"). A client such as
/// opencode copies it from an earlier reply of another model, so a fallback chain that crosses
/// providers would fail on the first upstream that does not know it.
pub(crate) struct StripReasoningDetails;

impl Extension for StripReasoningDetails {
    fn name(&self) -> &'static str {
        "strip-reasoning-details"
    }

    fn on_attempt(&self, ctx: &mut AttemptCtx<'_>) -> Flow {
        if KEEPS.iter().any(|keep| ctx.profile().starts_with(keep)) {
            return Flow::Continue;
        }
        let has = ctx
            .body()
            .and_then(|body| body.get("messages"))
            .and_then(Value::as_array)
            .is_some_and(|messages| {
                messages
                    .iter()
                    .any(|m| m.get("reasoning_details").is_some())
            });
        if !has {
            return Flow::Continue;
        }
        if let Some(messages) = ctx
            .body_mut()
            .and_then(|body| body.get_mut("messages"))
            .and_then(Value::as_array_mut)
        {
            for message in messages {
                if let Some(object) = message.as_object_mut() {
                    object.remove("reasoning_details");
                }
            }
        }
        Flow::Continue
    }
}

#[cfg(test)]
mod tests {
    use axum::body::Bytes;
    use axum::http::{Extensions, HeaderMap};
    use serde_json::json;

    use super::*;
    use crate::ext::{Api, AttemptTarget};

    fn run(profile: &str) -> Value {
        let body = json!({"messages": [
            {"role": "user", "content": "hi"},
            {"role": "assistant", "content": "x", "reasoning_details": [{"type": "reasoning.text"}]},
        ]});
        let headers = HeaderMap::new();
        let mut state = Extensions::new();
        let target = AttemptTarget {
            profile,
            model: "m",
            api: Api::Chat,
            client_path: "/v1/chat/completions",
            upstream_path: "/chat/completions",
            data_policy: crate::services::data_policy::DataPolicy::default(),
        };
        let mut ctx = AttemptCtx::new(target, &headers, Bytes::from(body.to_string()), &mut state);
        StripReasoningDetails.on_attempt(&mut ctx);
        let (_, sent) = ctx.into_parts();
        serde_json::from_slice(&sent).unwrap()
    }

    #[test]
    fn an_upstream_that_rejects_the_property_gets_none() {
        let sent = run("groq");
        assert!(sent["messages"][1].get("reasoning_details").is_none());
        assert_eq!(sent["messages"][1]["content"], "x");
    }

    #[test]
    fn openrouter_and_kilo_keep_it() {
        for profile in ["openrouter-free", "kilo"] {
            assert!(
                run(profile)["messages"][1]
                    .get("reasoning_details")
                    .is_some()
            );
        }
    }
}
