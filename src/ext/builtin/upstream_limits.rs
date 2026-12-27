use super::AttemptNote;
use crate::ext::{Extension, ResponseCtx, ResponseFlow};
use crate::services::error_class::is_entitlement;
use crate::services::quota::{QuotaNote, parse_error_body};
use crate::services::rate_limit::{
    BodyHint, CooldownHint, CooldownScope, HINT_CAP, MODEL_UNAVAILABLE_COOLDOWN, body_hint,
    reset_after,
};

/// Reads what a 400, 402, 403 or 429 body says about the limit it hit. An out-of-credits reply
/// cools the whole profile and tries the next fallback. A reset time in a 429 body cools the
/// model until then. A 400 saying the provider has no endpoint for the model cools the model
/// and tries the next fallback. The attempt loop applies the [`CooldownHint`] it leaves in the
/// request state.
pub(crate) struct UpstreamLimits;

impl UpstreamLimits {
    fn applies(status: u16) -> bool {
        matches!(status, 400 | 402 | 403 | 413 | 429)
    }
}

impl Extension for UpstreamLimits {
    fn name(&self) -> &'static str {
        "upstream-limits"
    }

    fn wants_error_body(&self, ctx: &ResponseCtx<'_>) -> bool {
        Self::applies(ctx.status().as_u16())
    }

    fn on_response(&self, ctx: &mut ResponseCtx<'_>) -> ResponseFlow {
        let status = ctx.status().as_u16();
        if !Self::applies(status) {
            return ResponseFlow::Continue;
        }
        let now = crate::services::store::now_ms();
        let wait = reset_after(ctx.headers(), i64::try_from(now).unwrap_or(0)).map(|(w, _)| w);
        let window = ctx
            .error_body()
            .and_then(|body| parse_error_body(status, body, wait, now));
        if let Some(window) = window {
            ctx.state_mut().insert(QuotaNote(window));
        }
        let Some(hint) = ctx.error_body().and_then(|body| body_hint(status, body)) else {
            return ResponseFlow::Continue;
        };
        match hint {
            BodyHint::OutOfCredits(message) => {
                let reason = format!("out of credits: {message}");
                ctx.state_mut().insert(AttemptNote(reason.clone()));
                // No balance or plan: cool the profile for the longest cooldown, not until the next request.
                let wait = is_entitlement(&reason).then_some(HINT_CAP);
                ctx.state_mut().insert(CooldownHint {
                    scope: CooldownScope::Profile,
                    wait,
                    reason,
                });
                ResponseFlow::RetryNext
            }
            BodyHint::RetryAfter(wait) => {
                ctx.state_mut().insert(CooldownHint {
                    scope: CooldownScope::Model,
                    wait: Some(wait),
                    reason: format!("rate limited: the body says retry in {} s", wait.as_secs()),
                });
                ResponseFlow::Continue
            }
            BodyHint::ModelUnavailable(message) => {
                let reason = format!("model unavailable upstream: {message}");
                ctx.state_mut().insert(AttemptNote(reason.clone()));
                ctx.state_mut().insert(CooldownHint {
                    scope: CooldownScope::Model,
                    wait: Some(MODEL_UNAVAILABLE_COOLDOWN),
                    reason,
                });
                ResponseFlow::RetryNext
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use axum::http::{Extensions, HeaderMap, StatusCode};
    use serde_json::{Value, json};

    use super::*;
    use crate::ext::{Api, ResponseTarget};

    fn run(status: u16, body: Option<Value>) -> (bool, ResponseFlow, Extensions) {
        run_with_headers(status, body, HeaderMap::new())
    }

    fn run_with_headers(
        status: u16,
        body: Option<Value>,
        mut headers: HeaderMap,
    ) -> (bool, ResponseFlow, Extensions) {
        let mut state = Extensions::new();
        let target = ResponseTarget {
            profile: "openai",
            model: "openai/gpt-5",
            api: Api::Chat,
            client_path: "/v1/chat/completions",
            copilot: false,
            last_attempt: false,
        };
        let status = StatusCode::from_u16(status).unwrap();
        let mut ctx = ResponseCtx::new(target, status, &mut headers, &mut state);
        let wants = UpstreamLimits.wants_error_body(&ctx);
        ctx.set_error_body(body);
        let flow = UpstreamLimits.on_response(&mut ctx);
        drop(ctx);
        (wants, flow, state)
    }

    #[test]
    fn credit_cooldown_prefers_the_upstream_reset_over_both_fallbacks() {
        for (status, message) in [(402, "Payment required"), (429, "Insufficient balance")] {
            let mut headers = HeaderMap::new();
            headers.insert("retry-after", "120".parse().unwrap());
            let body = json!({"error": {"message": message}});
            let (_, flow, state) = run_with_headers(status, Some(body), headers);

            assert_eq!(flow, ResponseFlow::RetryNext);
            let hint = state.get::<CooldownHint>().unwrap();
            assert_eq!(hint.scope, CooldownScope::Profile);
            assert_eq!(hint.wait, Some(Duration::from_secs(120)), "HTTP {status}");
        }
    }

    #[test]
    fn invalid_credit_reset_defers_to_the_configured_cooldown() {
        let mut headers = HeaderMap::new();
        headers.insert("retry-after", "soon".parse().unwrap());
        let body = json!({"error": {"message": "Payment required"}});
        let (_, _, state) = run_with_headers(402, Some(body), headers);

        let hint = state.get::<CooldownHint>().unwrap();
        assert_eq!((hint.scope, hint.wait), (CooldownScope::Profile, None));
    }

    #[test]
    fn out_of_credits_cools_the_profile_and_moves_on() {
        let body = json!({"error": {"message": "You exceeded your current quota", "code": "insufficient_quota"}});
        let (wants, flow, state) = run(429, Some(body));

        assert!(wants);
        assert_eq!(flow, ResponseFlow::RetryNext);
        let hint = state.get::<CooldownHint>().unwrap();
        assert_eq!((hint.scope, hint.wait), (CooldownScope::Profile, None));
        assert!(hint.reason.starts_with("out of credits: You exceeded"));
        assert!(state.get::<AttemptNote>().is_some());
    }

    #[test]
    fn zai_no_balance_cools_the_profile_for_the_longest_cooldown() {
        let body = json!({"error": {"code": "1113", "message": "Insufficient balance or no resource package. Please recharge."}});
        let (_, flow, state) = run(429, Some(body));

        assert_eq!(flow, ResponseFlow::RetryNext);
        let hint = state.get::<CooldownHint>().unwrap();
        assert_eq!(
            (hint.scope, hint.wait),
            (CooldownScope::Profile, Some(HINT_CAP))
        );
        assert!(hint.reason.contains("Insufficient balance"));
    }

    #[test]
    fn a_413_and_a_429_leave_a_quota_note_for_the_attempt_loop() {
        let too_large = json!({"error": {"message": "Request too large on tokens per minute (TPM): Limit 6000, Requested 9000."}});
        let (wants, _, state) = run(413, Some(too_large));
        assert!(wants);
        let note = state.get::<crate::services::quota::QuotaNote>().unwrap();
        assert_eq!(note.0.limit, Some(6000));
        let (_, _, state) = run(429, Some(json!({"error": {"message": "slow down"}})));
        assert!(state.get::<crate::services::quota::QuotaNote>().is_some());
    }

    #[test]
    fn a_body_reset_cools_the_model_without_changing_the_flow() {
        let body = json!({"error": {"message": "Please try again in 20s."}});
        let (_, flow, state) = run(429, Some(body));

        assert_eq!(flow, ResponseFlow::Continue);
        let hint = state.get::<CooldownHint>().unwrap();
        assert_eq!(
            (hint.scope, hint.wait),
            (CooldownScope::Model, Some(Duration::from_secs(20)))
        );
    }

    #[test]
    fn no_endpoint_for_the_model_cools_it_and_moves_on() {
        let body =
            json!({"error": {"message": "no model endpoints available given user constraints"}});
        let (wants, flow, state) = run(400, Some(body));

        assert!(wants);
        assert_eq!(flow, ResponseFlow::RetryNext);
        let hint = state.get::<CooldownHint>().unwrap();
        assert_eq!(
            (hint.scope, hint.wait),
            (CooldownScope::Model, Some(MODEL_UNAVAILABLE_COOLDOWN))
        );
        assert!(
            hint.reason
                .starts_with("model unavailable upstream: no model endpoints")
        );
        assert!(state.get::<AttemptNote>().is_some());
    }

    #[test]
    fn the_no_endpoint_message_on_a_429_is_not_read_as_unavailable() {
        let body = json!({"error": {"message": "no model endpoints available"}});
        let (_, flow, state) = run(429, Some(body));

        assert_eq!(flow, ResponseFlow::Continue);
        assert!(state.get::<CooldownHint>().is_none());
    }

    #[test]
    fn other_replies_leave_no_hint() {
        for (status, body) in [
            (429, None),
            (400, Some(json!({"error": {"message": "bad schema"}}))),
            (500, Some(json!({"error": {"code": "insufficient_quota"}}))),
        ] {
            let (wants, flow, state) = run(status, body);

            assert_eq!(wants, status != 500);
            assert_eq!(flow, ResponseFlow::Continue);
            assert!(state.get::<CooldownHint>().is_none());
        }
    }
}
