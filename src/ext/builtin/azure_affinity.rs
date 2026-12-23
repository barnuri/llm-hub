use axum::http::HeaderValue;
use sha2::{Digest, Sha256};

use crate::ext::{AttemptCtx, Extension, Flow};
use crate::services::{copilot_auto::bare_path, session_source};
use crate::utils::hex::to_hex;

pub(crate) const CLIENT_SESSION: &str = "x-client-session-id";

pub(super) struct AzureAffinity;

impl Extension for AzureAffinity {
    fn name(&self) -> &'static str {
        "azure-affinity"
    }

    fn on_attempt(&self, ctx: &mut AttemptCtx<'_>) -> Flow {
        if ctx
            .model()
            .split_once('/')
            .is_some_and(|(_, model)| model.starts_with("azure/"))
            && bare_path(ctx.upstream_path()).ends_with("/responses")
            && !ctx.headers().contains_key(CLIENT_SESSION)
            && let Some(session) = session_source::explicit(ctx.headers())
        {
            // Soft backend affinity keeps failover available without exposing the hub session id.
            let digest = to_hex(&Sha256::digest(session.as_bytes()));
            if let Ok(value) = HeaderValue::from_str(&digest) {
                ctx.headers_mut().insert(CLIENT_SESSION, value);
            }
        }
        Flow::Continue
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ext::{Api, AttemptTarget};
    use axum::http::{Extensions, HeaderMap};

    fn affinity(model: &str, path: &str, session: Option<&str>, own: bool) -> Option<HeaderValue> {
        let mut headers = HeaderMap::new();
        if let Some(session) = session {
            headers.insert(crate::consts::HEADER_SESSION_ID, session.parse().unwrap());
        }
        if own {
            headers.insert(CLIENT_SESSION, HeaderValue::from_static("caller"));
        }
        let mut state = Extensions::new();
        let target = AttemptTarget {
            profile: "gw",
            model,
            api: Api::Chat,
            client_path: "/chat/completions",
            upstream_path: path,
            data_policy: crate::services::data_policy::DataPolicy::default(),
        };
        let mut ctx = AttemptCtx::new(target, &headers, bytes::Bytes::new(), &mut state);
        AzureAffinity.on_attempt(&mut ctx);
        assert!(!ctx.headers().contains_key("x-session-pin"));
        ctx.headers().get(CLIENT_SESSION).cloned()
    }

    #[test]
    fn only_azure_responses_get_a_stable_opaque_default() {
        let model = "gw/azure/gpt";
        let path = "/v1/responses";
        let first = affinity(model, path, Some("one"), false).unwrap();
        assert_ne!(first, "one");
        assert_eq!(
            Some(first.clone()),
            affinity(model, "/responses?api-version=1", Some("one"), false)
        );
        assert_ne!(Some(first), affinity(model, path, Some("two"), false));
        assert_eq!(affinity(model, path, Some("one"), true).unwrap(), "caller");
        assert_eq!(affinity(model, path, None, false), None);
        assert_eq!(affinity("gw/other/gpt", path, Some("one"), false), None);
        assert_eq!(
            affinity(model, "/chat/completions", Some("one"), false),
            None
        );
    }
}
