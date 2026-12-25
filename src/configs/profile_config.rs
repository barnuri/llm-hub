use std::time::Duration;

#[derive(Debug, Clone, PartialEq)]
pub struct ProfileConfig {
    pub name: String,
    /// Optional UI label; routing / model ids always use `name`.
    pub display_name: Option<String>,
    pub base_url: String,
    pub api_key: String,
    pub extra_headers: Vec<(String, String)>,
    pub timeout_ms: Option<u64>,
    pub enabled: bool,
    /// `LLM_HUB_<NAME>_MODELS`: a non-empty list is an allowlist (exact ids or `*` globs). It also
    /// lists the models of an upstream with no /v1/models.
    pub static_models: Vec<String>,
    /// Default USD per 1M tokens for this profile (overridden by `model_prices`).
    pub pricing: crate::configs::TokenRates,
    /// Bare model id → rates for this profile.
    pub model_prices: std::collections::HashMap<String, crate::configs::TokenRates>,
    /// Local server llm-hub starts on demand; env-only, never set through the admin API.
    pub managed: Option<crate::configs::ManagedCommand>,
    /// Native GitHub Copilot auth; env-only, never set through the admin API.
    pub copilot: Option<crate::configs::CopilotAuth>,
    /// Keep this profile's idle prompt caches warm with pings. `LLM_HUB_<NAME>_KEEP_WARM`, on by
    /// default. The global `LLM_HUB_KEEP_WARM` switch still has the last word.
    pub keep_warm: bool,
    /// Globs over this profile's bare model ids (`*` matches any run of characters). A match is removed from
    /// routing, fallbacks, Smart Auto and every model list but the UI's. `LLM_HUB_<NAME>_EXCLUDE_MODELS`, comma-separated.
    pub exclude_models: Vec<String>,
    /// Longest wait for the first byte of a streamed Smart Auto attempt on this profile.
    /// `LLM_HUB_<NAME>_FIRST_BYTE_TIMEOUT_MS`, env-only. It beats the global limit and applies to
    /// a local server too; `0` turns the limit off for this profile. `None` uses the global rule.
    pub first_byte_timeout_ms: Option<u64>,
    /// Local model tuner and prefill guard settings; env-only, never set through the admin API.
    pub tuner: crate::configs::LocalTunerConfig,
    /// Models the hub serves itself when `LLM_HUB_<NAME>_KIND=local`; env-only, never set through
    /// the admin API.
    pub local: Option<crate::configs::LocalServingConfig>,
    /// `LLM_HUB_<NAME>_BUDGET_MONTHLY_USD`, env-only: this profile's monthly spend budget in USD.
    pub budget_monthly_usd: Option<f64>,
    /// How long an out-of-credits response cools this profile. `None` means this profile does not
    /// cool itself. An unset `LLM_HUB_<NAME>_QUOTA_COOLDOWN_SECS` uses the global value.
    pub quota_cooldown: Option<Duration>,
    /// Whether a Claude chat-completions request on this profile gets Bedrock-style
    /// `cache_control` breakpoints instead of a `prompt_cache_key`. `LLM_HUB_<NAME>_BEDROCK_CHAT_CACHE`,
    /// `true`/`false`. `None` auto-detects: on for any non-Copilot profile whenever the sent model
    /// looks like Bedrock Claude (`bedrock/claude-*` or `anthropic.claude-*`).
    pub bedrock_chat_cache: Option<bool>,
    /// The provider's data-handling policy. Unknown values resolve to `may-train`.
    pub data_policy: crate::services::data_policy::DataPolicy,
    /// Stable provider identity used by provider APIs. `None` for legacy profiles.
    pub provider: Option<String>,
    /// Known daily request quota from a built-in provider preset.
    pub known_quota_requests_per_day: Option<u64>,
    /// Further upstream keys of this profile, `LLM_HUB_<NAME>_API_KEY_2` to `_9`. The hub rotates
    /// between `api_key` and these, skipping a key that is cooling or rejected.
    pub extra_api_keys: Vec<String>,
    /// Operator settings when this profile connects another llm-hub.
    pub peer: Option<crate::configs::PeerConfig>,
}

impl ProfileConfig {
    /// True when `model` (a bare id; a `[1m]` window alias is ignored) matches an `exclude_models`
    /// glob, or falls outside a non-empty `static_models` allowlist.
    pub fn excludes_model(&self, model: &str) -> bool {
        let bare = crate::schemas::model_context::strip_window_suffix(model).0;
        let excluded = self
            .exclude_models
            .iter()
            .any(|glob| crate::utils::glob::glob_matches(glob, bare));
        excluded || (self.has_model_allowlist() && !self.matches_static_model(bare))
    }

    /// True when `static_models` is set: it names every model the profile may route to, so a
    /// provider such as Kilo cannot route to its paid catalog when `MODELS` lists exact free ids.
    pub fn has_model_allowlist(&self) -> bool {
        !self.static_models.is_empty()
    }

    fn matches_static_model(&self, bare: &str) -> bool {
        self.static_models
            .iter()
            .any(|glob| crate::utils::glob::glob_matches(glob, bare))
    }

    /// True when the free model groups may pick `model` from this profile. A profile that names
    /// `static_models` offers only those (globs allowed), because a provider such as Kilo lists its
    /// paid catalog next to the free models. A profile with none offers every model.
    pub fn offers_free_group_model(&self, model: &str) -> bool {
        let bare = crate::schemas::model_context::strip_window_suffix(model).0;
        self.static_models.is_empty() || self.matches_static_model(bare)
    }

    /// Every upstream key of this profile in order: `api_key` first, then the extras.
    pub fn keys(&self) -> Vec<&str> {
        std::iter::once(self.api_key.as_str())
            .chain(self.extra_api_keys.iter().map(String::as_str))
            .filter(|key| !key.is_empty())
            .collect()
    }

    /// Label shown in the UI — `display_name` when set, otherwise `name`.
    pub fn label(&self) -> &str {
        self.display_name
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or(&self.name)
    }

    /// True when the hub starts the server itself or the base URL points at this machine.
    pub fn is_local(&self) -> bool {
        if self.managed.is_some() {
            return true;
        }
        let Ok(url) = reqwest::Url::parse(&self.base_url) else {
            return false;
        };
        let Some(host) = url.host_str() else {
            return false;
        };
        let host = host.trim_start_matches('[').trim_end_matches(']');
        host.eq_ignore_ascii_case("localhost")
            || host
                .parse::<std::net::IpAddr>()
                .is_ok_and(|ip| ip.is_loopback())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn profile(base_url: &str) -> ProfileConfig {
        ProfileConfig {
            name: "p".into(),
            display_name: None,
            base_url: base_url.into(),
            api_key: String::new(),
            extra_headers: Vec::new(),
            timeout_ms: None,
            enabled: true,
            static_models: Vec::new(),
            pricing: crate::configs::TokenRates::default(),
            model_prices: std::collections::HashMap::new(),
            managed: None,
            copilot: None,
            keep_warm: true,
            exclude_models: Vec::new(),
            first_byte_timeout_ms: None,
            tuner: crate::configs::LocalTunerConfig::default(),
            local: None,
            budget_monthly_usd: None,
            quota_cooldown: None,
            bedrock_chat_cache: None,
            data_policy: crate::services::data_policy::DataPolicy::default(),
            provider: None,
            known_quota_requests_per_day: None,
            extra_api_keys: Vec::new(),
            peer: None,
        }
    }

    #[test]
    fn free_groups_offer_only_the_named_models_when_a_profile_names_any() {
        let mut p = profile("http://x");
        assert!(p.offers_free_group_model("anything"));

        p.static_models = vec!["kilo-auto/free".into(), "*:free".into()];
        assert!(p.offers_free_group_model("kilo-auto/free"));
        assert!(p.offers_free_group_model("nvidia/nemotron:free[1m]"));
        assert!(!p.offers_free_group_model("anthropic/claude-opus-5.5"));
    }

    #[test]
    fn static_models_are_an_enforced_allowlist() {
        let mut p = profile("http://x");
        assert!(!p.has_model_allowlist());
        assert!(!p.excludes_model("anything"));

        p.static_models = vec!["kilo-auto/free".into(), "nvidia/nemotron:free".into()];
        assert!(p.has_model_allowlist());
        assert!(!p.excludes_model("kilo-auto/free"));
        assert!(!p.excludes_model("nvidia/nemotron:free[1m]"));
        assert!(
            p.excludes_model("google/gemini-3-flash"),
            "an exact-id list is an allowlist too"
        );

        p.static_models = vec!["kilo-auto/free".into(), "*:free".into()];
        assert!(p.has_model_allowlist());
        assert!(!p.excludes_model("kilo-auto/free"));
        assert!(!p.excludes_model("minimax/minimax-m2.5:free[1m]"));
        assert!(p.excludes_model("minimax/minimax-m2.5"));
        assert!(p.excludes_model("anthropic/claude-opus-4.5"));
    }

    #[test]
    fn excludes_model_matches_globs_and_ignores_a_window_alias() {
        let mut p = profile("http://x");
        assert!(!p.excludes_model("gpt-4o"));

        p.exclude_models = vec!["gpt-4*".into(), "exact".into()];
        assert!(p.excludes_model("gpt-4o"));
        assert!(p.excludes_model("gpt-4o[1m]"));
        assert!(p.excludes_model("exact"));
        assert!(!p.excludes_model("exact-not"));
        assert!(!p.excludes_model("llama"));
    }

    #[test]
    fn loopback_and_localhost_urls_are_local() {
        assert!(profile("http://127.0.0.1:11436/v1").is_local());
        assert!(profile("http://LOCALHOST:1234/v1").is_local());
        assert!(profile("http://[::1]:8080").is_local());
    }

    #[test]
    fn remote_or_unparseable_urls_are_not_local() {
        assert!(!profile("https://api.githubcopilot.com").is_local());
        assert!(!profile("http://10.0.0.5:8080").is_local());
        assert!(!profile("not a url").is_local());
    }
}
