use crate::configs::ProfileConfig;
use crate::services::data_policy::DataPolicy;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProviderPreset {
    pub name: &'static str,
    pub display_name: &'static str,
    pub base_url: &'static str,
    pub models: &'static [&'static str],
    pub policy: DataPolicy,
    pub requests_per_day: Option<u64>,
}

const PRESETS: &[ProviderPreset] = &[
    ProviderPreset {
        name: "cerebras",
        display_name: "Cerebras",
        base_url: "https://api.cerebras.ai/v1",
        models: &["llama-3.3-70b", "qwen-3-32b"],
        policy: DataPolicy::MayTrain,
        requests_per_day: Some(14_400),
    },
    ProviderPreset {
        name: "openrouter-free",
        display_name: "OpenRouter Free",
        base_url: "https://openrouter.ai/api/v1",
        models: &[":free"],
        policy: DataPolicy::MayTrain,
        requests_per_day: Some(200),
    },
    ProviderPreset {
        name: "mistral",
        display_name: "Mistral",
        base_url: "https://api.mistral.ai/v1",
        models: &[],
        policy: DataPolicy::MayTrain,
        requests_per_day: None,
    },
    ProviderPreset {
        name: "zen",
        display_name: "OpenCode Zen",
        base_url: "https://opencode.ai/zen/v1",
        models: &[],
        policy: DataPolicy::NoTrain,
        requests_per_day: None,
    },
    ProviderPreset {
        name: "kilo",
        display_name: "Kilo",
        base_url: "https://api.kilo.ai/openai/v1",
        models: &[],
        policy: DataPolicy::NoTrain,
        requests_per_day: None,
    },
];

#[must_use]
pub fn find(name: &str) -> Option<&'static ProviderPreset> {
    PRESETS
        .iter()
        .find(|preset| preset.name.eq_ignore_ascii_case(name.trim()))
}

impl ProviderPreset {
    #[must_use]
    pub fn profile(&self, api_key: String) -> ProfileConfig {
        ProfileConfig {
            name: self.name.to_owned(),
            display_name: Some(self.display_name.to_owned()),
            base_url: self.base_url.to_owned(),
            api_key,
            extra_headers: Vec::new(),
            timeout_ms: None,
            enabled: true,
            static_models: self
                .models
                .iter()
                .map(|model| (*model).to_owned())
                .collect(),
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
            data_policy: self.policy,
            provider: Some(self.name.to_owned()),
            known_quota_requests_per_day: self.requests_per_day,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_named_preset_builds_a_matching_profile() {
        for preset in PRESETS {
            let profile = preset.profile("secret".into());
            assert_eq!(profile.name, preset.name);
            assert_eq!(profile.data_policy, preset.policy);
            assert_eq!(profile.provider.as_deref(), Some(preset.name));
            assert_eq!(
                profile.known_quota_requests_per_day,
                preset.requests_per_day
            );
        }
    }

    #[test]
    fn unknown_provider_has_no_preset() {
        assert!(find("unknown").is_none());
    }
}
