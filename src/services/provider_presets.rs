use std::collections::HashMap;

const KILO_URL: &str = "https://ai-gateway.kilo.ai/api/v1";
const COPILOT_URL: &str = "https://api.githubcopilot.com";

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
