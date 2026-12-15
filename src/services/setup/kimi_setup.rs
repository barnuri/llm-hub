use std::path::PathBuf;

use super::config_paths::ConfigPaths;
use super::marked_block::MarkedBlock;
use super::setup_plan::SetupOutcome;
use crate::services::launch::hub_endpoint::HubEndpoint;

/// `llm-hub setup kimi`: a `[providers.llm-hub]` (`type = "openai_legacy"`, the Chat Completions
/// route) and a `[models.llm-hub]` table in `~/.kimi/config.toml` (`$KIMI_SHARE_DIR`)
/// (MoonshotAI/kimi-cli, docs/en/configuration/config-files.md, providers.md and env-vars.md, read
/// 2026-12-15). `api_key` is empty in the file: `KIMI_API_KEY` overrides it, and `llm-hub kimi`
/// sets that variable. The docs do not say whether an empty `api_key` is accepted without the
/// override. `default_model` stays the user's: pick `llm-hub` with `/model`.
#[derive(Debug)]
pub struct KimiSetup;

impl KimiSetup {
    const FILE: &str = "config.toml";

    fn path(lookup: impl Fn(&str) -> Option<String>) -> Result<PathBuf, String> {
        Ok(ConfigPaths::dir(lookup, "KIMI_SHARE_DIR", ".kimi")?.join(Self::FILE))
    }

    /// # Errors
    /// Returns a message when no config dir is known or the existing file cannot be read.
    pub fn plan(
        lookup: impl Fn(&str) -> Option<String>,
        endpoint: &HubEndpoint,
    ) -> Result<SetupOutcome, String> {
        let body = format!(
            "[providers.llm-hub]\ntype = \"openai_legacy\"\nbase_url = {url}\napi_key = \"\"\n\n[models.llm-hub]\nprovider = \"llm-hub\"\nmodel = \"hub/smart-auto-balance\"\nmax_context_size = 131072",
            url = serde_json::Value::from(endpoint.v1_url()),
        );
        MarkedBlock::outcome(&Self::path(lookup)?, "kimi", &body)
    }

    /// # Errors
    /// Returns a message when no config dir is known or the file cannot be read.
    pub fn unplan(lookup: impl Fn(&str) -> Option<String>) -> Result<SetupOutcome, String> {
        MarkedBlock::removal(&Self::path(lookup)?)
    }

    /// # Errors
    /// Returns a message when no config dir is known or the file cannot be read.
    pub fn status(lookup: impl Fn(&str) -> Option<String>) -> Result<String, String> {
        MarkedBlock::status(&Self::path(lookup)?)
    }

    /// Printed after the write.
    #[must_use]
    pub fn notes() -> &'static str {
        "Pick the llm-hub model in kimi with /model, or start it with `llm-hub kimi` (sets KIMI_API_KEY)."
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn endpoint() -> HubEndpoint {
        HubEndpoint::from_lookup(|name| {
            (name == "LLM_HUB_URL").then(|| "http://hub:8410".to_string())
        })
    }

    fn share(dir: &tempfile::TempDir) -> impl Fn(&str) -> Option<String> + use<> {
        let value = dir.path().to_string_lossy().to_string();
        move |name| (name == "KIMI_SHARE_DIR").then(|| value.clone())
    }

    #[test]
    fn the_tables_join_the_user_file_and_hold_no_key() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("config.toml"), "default_model = \"k2\"\n").unwrap();

        KimiSetup::plan(share(&dir), &endpoint())
            .unwrap()
            .apply(false)
            .unwrap();

        let text = std::fs::read_to_string(dir.path().join("config.toml")).unwrap();
        assert!(text.starts_with("default_model = \"k2\""));
        assert!(text.contains("type = \"openai_legacy\""));
        assert!(text.contains("base_url = \"http://hub:8410/v1\""));
        assert!(text.contains("api_key = \"\""));
        assert!(dir.path().join("config.toml.llm-hub.bak").exists());
    }

    #[test]
    fn setup_twice_is_a_no_op_and_unsetup_restores_the_user_lines() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("config.toml"), "default_model = \"k2\"\n").unwrap();

        KimiSetup::plan(share(&dir), &endpoint())
            .unwrap()
            .apply(false)
            .unwrap();
        let again = KimiSetup::plan(share(&dir), &endpoint())
            .unwrap()
            .apply(false)
            .unwrap();
        assert!(again.contains("already up to date"));
        assert!(
            KimiSetup::status(share(&dir))
                .unwrap()
                .starts_with("configured")
        );

        KimiSetup::unplan(share(&dir))
            .unwrap()
            .apply(false)
            .unwrap();
        assert_eq!(
            std::fs::read_to_string(dir.path().join("config.toml")).unwrap(),
            "default_model = \"k2\"\n"
        );
        assert!(
            KimiSetup::status(share(&dir))
                .unwrap()
                .starts_with("not configured")
        );
    }
}
