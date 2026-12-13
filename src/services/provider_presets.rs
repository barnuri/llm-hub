use std::collections::HashMap;

use crate::configs::ProfileConfig;
use crate::services::data_policy::DataPolicy;

const KILO_URL: &str = "https://ai-gateway.kilo.ai/api/v1";
const COPILOT_URL: &str = "https://api.githubcopilot.com";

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
        policy: DataPolicy::NoTrain,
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
        policy: DataPolicy::MayTrain,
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
            model_prices: HashMap::new(),
            managed: None,
            copilot: None,
            peer: None,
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

/// Adds built-in provider defaults when the corresponding opt-in flag is true.
#[derive(Debug)]
pub struct ProviderPresets;

impl ProviderPresets {
    pub fn apply(vars: &mut HashMap<String, String>) {
        Self::kilo(vars);
        Self::copilot_free(vars);
    }

    fn kilo(vars: &mut HashMap<String, String>) {
        if !Self::enabled(vars, "LLM_HUB_KILO_PRESET") {
            return;
        }
        vars.entry("LLM_HUB_KILO_BASE_URL".into())
            .or_insert_with(|| KILO_URL.into());
        vars.entry("LLM_HUB_KILO_DISPLAY_NAME".into())
            .or_insert_with(|| "Kilo Cloud Free".into());
        vars.entry("LLM_HUB_KILO_INPUT_USD_PER_1M".into())
            .or_insert_with(|| "0".into());
        vars.entry("LLM_HUB_KILO_OUTPUT_USD_PER_1M".into())
            .or_insert_with(|| "0".into());
    }

    fn copilot_free(vars: &mut HashMap<String, String>) {
        if !Self::enabled(vars, "LLM_HUB_COPILOT_FREE_PRESET") {
            return;
        }
        vars.entry("LLM_HUB_COPILOT_FREE_BASE_URL".into())
            .or_insert_with(|| COPILOT_URL.into());
        vars.entry("LLM_HUB_COPILOT_FREE_AUTH".into())
            .or_insert_with(|| "github-copilot".into());
        vars.entry("LLM_HUB_COPILOT_FREE_DISPLAY_NAME".into())
            .or_insert_with(|| "GitHub Copilot Free".into());
    }

    fn enabled(vars: &HashMap<String, String>, key: &str) -> bool {
        vars.get(key)
            .map(|value| value.trim())
            .is_some_and(|value| value.eq_ignore_ascii_case("true") || value == "1")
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
    fn presets_follow_primary_data_terms() {
        assert_eq!(
            find("cerebras").map(|preset| preset.policy),
            Some(DataPolicy::NoTrain)
        );
        assert_eq!(
            find("kilo").map(|preset| preset.policy),
            Some(DataPolicy::MayTrain)
        );
    }

    #[test]
    fn unknown_provider_has_no_preset() {
        assert!(find("unknown").is_none());
    }

    #[test]
    fn presets_are_opt_in() {
        let mut vars = HashMap::new();
        ProviderPresets::apply(&mut vars);

        assert!(!vars.contains_key("LLM_HUB_KILO_BASE_URL"));
        assert!(!vars.contains_key("LLM_HUB_COPILOT_FREE_BASE_URL"));
    }

    #[test]
    fn kilo_preset_adds_the_known_gateway_defaults() {
        let mut vars = HashMap::from([("LLM_HUB_KILO_PRESET".into(), "true".into())]);
        ProviderPresets::apply(&mut vars);

        assert_eq!(vars["LLM_HUB_KILO_BASE_URL"], KILO_URL);
        assert_eq!(vars["LLM_HUB_KILO_INPUT_USD_PER_1M"], "0");
        assert_eq!(vars["LLM_HUB_KILO_DISPLAY_NAME"], "Kilo Cloud Free");
    }

    #[test]
    fn copilot_free_uses_the_native_auth_flow() {
        let mut vars = HashMap::from([("LLM_HUB_COPILOT_FREE_PRESET".into(), "1".into())]);
        ProviderPresets::apply(&mut vars);

        assert_eq!(vars["LLM_HUB_COPILOT_FREE_BASE_URL"], COPILOT_URL);
        assert_eq!(vars["LLM_HUB_COPILOT_FREE_AUTH"], "github-copilot");
    }

    #[test]
    fn operator_values_win_over_presets() {
        let mut vars = HashMap::from([
            ("LLM_HUB_KILO_PRESET".into(), "true".into()),
            ("LLM_HUB_KILO_BASE_URL".into(), "http://override".into()),
            ("LLM_HUB_COPILOT_FREE_PRESET".into(), "true".into()),
            (
                "LLM_HUB_COPILOT_FREE_AUTH".into(),
                "github-copilot-vscode".into(),
            ),
        ]);
        ProviderPresets::apply(&mut vars);

        assert_eq!(vars["LLM_HUB_KILO_BASE_URL"], "http://override");
        assert_eq!(vars["LLM_HUB_COPILOT_FREE_AUTH"], "github-copilot-vscode");
    }
}
