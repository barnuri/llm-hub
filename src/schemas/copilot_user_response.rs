use std::collections::HashMap;

use serde::Deserialize;

use crate::schemas::copilot_endpoints::CopilotEndpoints;
use crate::schemas::copilot_quota_snapshot::CopilotQuotaSnapshot;

/// Body of `GET copilot_internal/user`: the opencode flow's entitlement and
/// base-URL lookup, and the source of the Copilot quota.
#[derive(Debug, Clone, Default, PartialEq, Deserialize)]
pub struct CopilotUserResponse {
    pub access_type_sku: Option<String>,
    pub copilot_plan: Option<String>,
    pub chat_enabled: Option<bool>,
    pub can_signup_for_limited: Option<bool>,
    pub endpoints: Option<CopilotEndpoints>,
    pub quota_snapshots: Option<HashMap<String, CopilotQuotaSnapshot>>,
    pub quota_reset_date_utc: Option<String>,
    pub quota_reset_date: Option<String>,
}

/// Whether an account needs the business endpoint, read from `copilot_internal/user`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BusinessEndpointNeed {
    /// A business or enterprise account served from the business endpoint.
    Business,
    /// An individual account, or no business signal in the response.
    NotNeeded,
    /// A business or enterprise seat served from another Copilot host.
    OtherEndpoint,
}

const BUSINESS_API_HOST: &str = "api.business.githubcopilot.com";
/// Prefix of the business SKUs: `copilot_for_business_seat` and `copilot_for_business_seat_quota`.
const BUSINESS_SKU: &str = "copilot_for_business_seat";

impl CopilotUserResponse {
    /// Classifies the account by `endpoints.api`, `copilot_plan` and `access_type_sku`.
    ///
    /// The business host decides alone. A business or enterprise plan or seat counts when the
    /// response names no API host. A seat on any other Copilot host is `OtherEndpoint`, because
    /// `LLM_HUB_COPILOT_BUSINESS_ONLY=true` would reject that host.
    pub fn business_endpoint_need(&self) -> BusinessEndpointNeed {
        let host = self
            .endpoints
            .as_ref()
            .and_then(|e| e.api.as_deref())
            .and_then(|api| reqwest::Url::parse(api).ok())
            .and_then(|url| url.host_str().map(str::to_ascii_lowercase));
        if host.as_deref() == Some(BUSINESS_API_HOST) {
            return BusinessEndpointNeed::Business;
        }
        let plan = self
            .copilot_plan
            .as_deref()
            .is_some_and(|p| matches!(p.to_ascii_lowercase().as_str(), "business" | "enterprise"));
        let sku = self
            .access_type_sku
            .as_deref()
            .is_some_and(|s| s.to_ascii_lowercase().starts_with(BUSINESS_SKU));
        match (plan || sku, host) {
            (false, _) => BusinessEndpointNeed::NotNeeded,
            (true, None) => BusinessEndpointNeed::Business,
            (true, Some(_)) => BusinessEndpointNeed::OtherEndpoint,
        }
    }

    /// Why this account cannot chat, or `None` when it can.
    ///
    /// Only an explicit `chat_enabled: false` denies access; a missing field does not.
    /// The wording matches opencode's `copilotEntitlementError`.
    pub fn entitlement_error(&self) -> Option<&'static str> {
        if self.chat_enabled != Some(false) {
            return None;
        }
        if self.can_signup_for_limited == Some(true) {
            return Some(
                "This GitHub account is not signed up for GitHub Copilot. Sign up for Copilot Free at https://github.com/features/copilot/plans and connect again.",
            );
        }
        Some(
            "This GitHub account does not have GitHub Copilot access. It needs an active Copilot subscription or a seat assigned by an organization.",
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(body: &str) -> CopilotUserResponse {
        serde_json::from_str(body).unwrap()
    }

    #[test]
    fn deserialises_business_body() {
        let user = parse(
            r#"{"login":"octocat","access_type_sku":"copilot_for_business_seat",
                "copilot_plan":"business","chat_enabled":true,"can_signup_for_limited":false,
                "endpoints":{"api":"https://api.business.githubcopilot.com",
                "proxy":"https://proxy.business.githubcopilot.com"}}"#,
        );
        assert_eq!(user.chat_enabled, Some(true));
        assert_eq!(user.can_signup_for_limited, Some(false));
        assert_eq!(
            user.endpoints.and_then(|e| e.api).as_deref(),
            Some("https://api.business.githubcopilot.com")
        );
    }

    #[test]
    fn business_host_needs_the_business_endpoint() {
        let user = parse(
            r#"{"copilot_plan":"business","endpoints":{"api":"https://api.business.githubcopilot.com"}}"#,
        );
        assert_eq!(
            user.business_endpoint_need(),
            BusinessEndpointNeed::Business
        );
    }

    #[test]
    fn business_and_enterprise_plans_without_a_host_need_it() {
        for body in [
            r#"{"copilot_plan":"business"}"#,
            r#"{"copilot_plan":"Enterprise"}"#,
            r#"{"access_type_sku":"copilot_for_business_seat"}"#,
            r#"{"access_type_sku":"copilot_for_business_seat_quota"}"#,
            r#"{"access_type_sku":"Copilot_For_Business_Seat_Quota"}"#,
        ] {
            assert_eq!(
                parse(body).business_endpoint_need(),
                BusinessEndpointNeed::Business,
                "{body}"
            );
        }
    }

    #[test]
    fn individual_account_does_not_need_it() {
        for body in [
            r#"{"copilot_plan":"individual","access_type_sku":"free_limited_copilot","endpoints":{"api":"https://api.individual.githubcopilot.com"}}"#,
            r#"{"copilot_plan":"individual_pro"}"#,
            "{}",
        ] {
            assert_eq!(
                parse(body).business_endpoint_need(),
                BusinessEndpointNeed::NotNeeded,
                "{body}"
            );
        }
    }

    #[test]
    fn enterprise_seat_on_another_host_is_flagged() {
        let user = parse(
            r#"{"copilot_plan":"enterprise","endpoints":{"api":"https://api.enterprise.githubcopilot.com"}}"#,
        );
        assert_eq!(
            user.business_endpoint_need(),
            BusinessEndpointNeed::OtherEndpoint
        );
    }

    #[test]
    fn missing_fields_are_none() {
        let user = parse(r#"{"login":"octocat"}"#);
        assert_eq!(user, CopilotUserResponse::default());
    }

    #[test]
    fn enabled_account_has_no_entitlement_error() {
        assert_eq!(parse(r#"{"chat_enabled":true}"#).entitlement_error(), None);
    }

    #[test]
    fn unknown_chat_state_has_no_entitlement_error() {
        assert_eq!(parse("{}").entitlement_error(), None);
    }

    #[test]
    fn signup_eligible_account_gets_signup_message() {
        let user = parse(r#"{"chat_enabled":false,"can_signup_for_limited":true}"#);
        let message = user.entitlement_error().unwrap();
        assert!(message.starts_with("This GitHub account is not signed up for GitHub Copilot."));
        assert!(message.contains("https://github.com/features/copilot/plans"));
    }

    #[test]
    fn ineligible_account_gets_no_access_message() {
        for body in [
            r#"{"chat_enabled":false,"can_signup_for_limited":false}"#,
            r#"{"chat_enabled":false}"#,
        ] {
            let message = parse(body).entitlement_error().unwrap();
            assert!(
                message.starts_with("This GitHub account does not have GitHub Copilot access.")
            );
        }
    }
}
