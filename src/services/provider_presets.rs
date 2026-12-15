use std::collections::HashMap;

use crate::configs::ProfileConfig;
use crate::services::data_policy::DataPolicy;

const KILO_URL: &str = "https://ai-gateway.kilo.ai/api/v1";
const COPILOT_URL: &str = "https://api.githubcopilot.com";

/// Placeholder in a preset base URL that the caller fills with its own account id.
pub const ACCOUNT_ID_PLACEHOLDER: &str = "{account_id}";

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
    // Policies follow each vendor's own terms, read 2026-12-14:
    // Groq Services Agreement: no training on Inputs or Outputs. Cloudflare Workers AI data-usage
    // page: "does not use Customer Content ... to train AI models". Cerebras Terms of Service:
    // no right to train on Service Content, and the privacy policy keeps no inputs or outputs.
    // Gemini API terms: unpaid-tier content improves Google products. NVIDIA API Trial Terms 3.3:
    // content is collected "to improve NVIDIA products ... including AI models". Kilo: free
    // models may log and train. GitHub Models is retired (2026-07-30), so it has no preset.
    ProviderPreset {
        name: "groq",
        display_name: "Groq",
        base_url: "https://api.groq.com/openai/v1",
        models: &[],
        policy: DataPolicy::NoTrain,
        requests_per_day: None,
    },
    ProviderPreset {
        name: "gemini",
        display_name: "Gemini Free",
        base_url: "https://generativelanguage.googleapis.com/v1beta/openai",
        // The listing also holds embedding, image, video and audio models. Only Gemini chat models
        // are offered to the free groups (the id may start with `models/`).
        models: &["*gemini-*"],
        policy: DataPolicy::MayTrain,
        requests_per_day: None,
    },
    ProviderPreset {
        name: "nvidia",
        display_name: "NVIDIA NIM",
        base_url: "https://integrate.api.nvidia.com/v1",
        models: &[],
        policy: DataPolicy::MayTrain,
        requests_per_day: None,
    },
    ProviderPreset {
        name: "zai",
        display_name: "Z.ai GLM Flash",
        base_url: "https://api.z.ai/api/paas/v4",
        // Only the free Flash models: Z.ai's other GLM models are paid.
        models: &["glm-4.7-flash", "glm-4.5-flash", "glm-4.6v-flash"],
        policy: DataPolicy::NoTrain,
        requests_per_day: None,
    },
    ProviderPreset {
        name: "cohere",
        display_name: "Cohere Trial",
        base_url: "https://api.cohere.ai/compatibility/v1",
        // A trial key gets 1,000 calls a month, so it is the last resort.
        models: &[],
        policy: DataPolicy::MayTrain,
        requests_per_day: None,
    },
    // Added 2026-12-15 from the vendor free-tier research (agent-sandbox docs/free-sources-2026-12.md).
    // OVHcloud AI Endpoints: anonymous OpenAI-compatible lane, no key, no card; the docs say the
    // data is never used for training. The listing holds embedding, speech, image and guard models
    // too, so the chat models are named. Anonymous capacity is 2 requests a minute per model.
    ProviderPreset {
        name: "ovh",
        display_name: "OVHcloud AI Endpoints",
        base_url: "https://oai.endpoints.kepler.ai.cloud.ovh.net/v1",
        models: &[
            "gpt-oss-120b",
            "Qwen3.8-27B",
            "Qwen3.6-27B",
            "DeepSeek-V4.1-Flash-1017",
            "Meta-Llama-3_3-70B-Instruct",
        ],
        policy: DataPolicy::NoTrain,
        requests_per_day: None,
    },
    // Regolo AI: 30-day trial with 1M tokens a day, no card; zero data retention and no training
    // (regolo.ai/faq). The listing holds embedding, rerank, image and OCR models, so chat models are named.
    ProviderPreset {
        name: "regolo",
        display_name: "Regolo AI Trial",
        base_url: "https://api.regolo.ai/v1",
        models: &[
            "glm5.2",
            "glm5.3",
            "gpt-oss-120b",
            "qwen3.8-27b",
            "qwen3.5-122b",
            "deepseek-v4.1-flash",
            "mistral-small-4-119b",
            "gemma4-31b",
        ],
        policy: DataPolicy::NoTrain,
        requests_per_day: None,
    },
    // FreeInference (Harvard SEAS research service): free API key, no card. Terms (2026-12-07): all
    // prompts and responses may be logged and used for research, so it is may-train.
    ProviderPreset {
        name: "freeinference",
        display_name: "FreeInference (Harvard)",
        base_url: "https://freeinference.org/v1",
        models: &[],
        policy: DataPolicy::MayTrain,
        requests_per_day: None,
    },
    ProviderPreset {
        name: "cloudflare",
        display_name: "Cloudflare Workers AI",
        base_url: "https://api.cloudflare.com/client/v4/accounts/{account_id}/ai/v1",
        // Workers AI has no model listing (GET /models answers 405), so the preset names the models.
        models: &[
            "@cf/meta/llama-3.3-70b-instruct-fp8-fast",
            "@cf/openai/gpt-oss-20b",
            "@cf/mistralai/mistral-small-3.1-24b-instruct",
            "@cf/meta/llama-3.2-3b-instruct",
        ],
        policy: DataPolicy::NoTrain,
        requests_per_day: None,
    },
];

/// Every free provider preset, in routing order.
#[must_use]
pub fn all() -> &'static [ProviderPreset] {
    PRESETS
}

#[must_use]
pub fn find(name: &str) -> Option<&'static ProviderPreset> {
    PRESETS
        .iter()
        .find(|preset| preset.name.eq_ignore_ascii_case(name.trim()))
}

impl ProviderPreset {
    /// True when the base URL needs the caller's account id.
    #[must_use]
    pub fn needs_account_id(&self) -> bool {
        self.base_url.contains(ACCOUNT_ID_PLACEHOLDER)
    }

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
            extra_api_keys: Vec::new(),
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
    fn new_free_presets_follow_vendor_terms_and_start_without_a_key() {
        let policy = |name: &str| find(name).map(|preset| preset.policy);
        assert_eq!(policy("groq"), Some(DataPolicy::NoTrain));
        assert_eq!(policy("cloudflare"), Some(DataPolicy::NoTrain));
        assert_eq!(policy("gemini"), Some(DataPolicy::MayTrain));
        assert_eq!(policy("nvidia"), Some(DataPolicy::MayTrain));
        assert_eq!(policy("zai"), Some(DataPolicy::NoTrain));
        assert_eq!(policy("cohere"), Some(DataPolicy::MayTrain));
        assert_eq!(policy("ovh"), Some(DataPolicy::NoTrain));
        assert_eq!(policy("regolo"), Some(DataPolicy::NoTrain));
        assert_eq!(policy("freeinference"), Some(DataPolicy::MayTrain));
        assert_eq!(
            find("zai").unwrap().models,
            ["glm-4.7-flash", "glm-4.5-flash", "glm-4.6v-flash"]
        );
        assert!(find("github-models").is_none());
        let cloudflare = find("cloudflare").unwrap();
        assert!(cloudflare.needs_account_id());
        assert!(!find("groq").unwrap().needs_account_id());
    }

    #[test]
    fn vendor_free_tier_presets_name_chat_models_only() {
        let ovh = find("ovh").unwrap();
        assert!(ovh.models.contains(&"gpt-oss-120b"));
        assert!(
            ovh.models
                .iter()
                .all(|m| !m.contains("whisper") && !m.contains("Guard"))
        );
        let regolo = find("regolo").unwrap();
        assert!(
            regolo
                .models
                .iter()
                .all(|m| !m.contains("brick") && !m.contains("ocr"))
        );
        assert!(find("freeinference").unwrap().models.is_empty());
    }

    #[test]
    fn every_preset_uses_https_and_a_unique_name() {
        let mut names = std::collections::HashSet::new();
        for preset in all() {
            assert!(preset.base_url.starts_with("https://"), "{}", preset.name);
            assert!(names.insert(preset.name), "duplicate {}", preset.name);
        }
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
    fn cloudflare_preset_names_its_models_because_it_has_no_listing() {
        let preset = find("cloudflare").unwrap();

        assert!(
            preset
                .models
                .contains(&"@cf/meta/llama-3.3-70b-instruct-fp8-fast")
        );
        assert!(preset.models.iter().all(|model| model.starts_with("@cf/")));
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
