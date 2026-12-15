use std::path::PathBuf;

use super::config_paths::ConfigPaths;
use super::marked_block::MarkedBlock;
use super::setup_plan::{SetupOutcome, SetupPlan};
use crate::services::launch::hub_endpoint::HubEndpoint;

/// `llm-hub setup hermes`: a `model:` block (`provider: custom`, `base_url`, `key_env`) in
/// `~/.hermes/config.yaml` (`$HERMES_HOME`) (hermes-agent.nousresearch.com/docs/integrations/
/// providers, read 2026-12-15). A YAML file has one `model:` key, so when the user already has
/// one the setup writes nothing and prints the block to merge by hand. `key_env` is shown in the
/// docs only as a commented field.
#[derive(Debug)]
pub struct HermesSetup;

impl HermesSetup {
    fn path(lookup: impl Fn(&str) -> Option<String>) -> Result<PathBuf, String> {
        Ok(ConfigPaths::dir(lookup, "HERMES_HOME", ".hermes")?.join("config.yaml"))
    }

    fn body(endpoint: &HubEndpoint) -> String {
        format!(
            "model:\n  default: hub/smart-auto-balance\n  provider: custom\n  base_url: {}\n  key_env: {}",
            endpoint.v1_url(),
            HubEndpoint::api_key_var()
        )
    }

    fn has_model_key(text: &str) -> bool {
        MarkedBlock::without_block(text)
            .lines()
            .any(|line| line.starts_with("model:"))
    }

    /// # Errors
    /// Returns a message when no config dir is known or the existing file cannot be read.
    pub fn plan(
        lookup: impl Fn(&str) -> Option<String>,
        endpoint: &HubEndpoint,
    ) -> Result<SetupOutcome, String> {
        let path = Self::path(lookup)?;
        let existing = SetupPlan::read_existing(&path)?;
        if existing.as_deref().is_some_and(Self::has_model_key) {
            return Ok(SetupOutcome::Manual(format!(
                "{} already has a model: block, so nothing was changed. Replace it with:\n{}",
                path.display(),
                Self::body(endpoint)
            )));
        }
        MarkedBlock::outcome(&path, "hermes", &Self::body(endpoint))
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
        "Export LLM_HUB_API_KEY (or put it in ~/.hermes/.env) before you start hermes."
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

    fn hermes_home(dir: &tempfile::TempDir) -> impl Fn(&str) -> Option<String> + use<> {
        let value = dir.path().to_string_lossy().to_string();
        move |name| (name == "HERMES_HOME").then(|| value.clone())
    }

    #[test]
    fn a_file_without_a_model_key_gets_the_block_and_unsetup_removes_it() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("config.yaml");
        std::fs::write(&file, "display:\n  skin: dark\n").unwrap();

        HermesSetup::plan(hermes_home(&dir), &endpoint())
            .unwrap()
            .apply(false)
            .unwrap();
        let text = std::fs::read_to_string(&file).unwrap();
        assert!(text.starts_with("display:\n  skin: dark"));
        assert!(text.contains("  base_url: http://hub:8410/v1"));
        assert!(text.contains("  key_env: LLM_HUB_API_KEY"));
        let again = HermesSetup::plan(hermes_home(&dir), &endpoint())
            .unwrap()
            .apply(false)
            .unwrap();
        assert!(again.contains("already up to date"));

        HermesSetup::unplan(hermes_home(&dir))
            .unwrap()
            .apply(false)
            .unwrap();
        assert_eq!(
            std::fs::read_to_string(&file).unwrap(),
            "display:\n  skin: dark\n"
        );
    }

    #[test]
    fn an_existing_model_key_is_never_touched() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("config.yaml");
        std::fs::write(&file, "model:\n  default: x\n").unwrap();

        let outcome = HermesSetup::plan(hermes_home(&dir), &endpoint()).unwrap();

        assert!(
            matches!(&outcome, SetupOutcome::Manual(text) if text.contains("provider: custom"))
        );
        outcome.apply(false).unwrap();
        assert_eq!(
            std::fs::read_to_string(&file).unwrap(),
            "model:\n  default: x\n"
        );
    }
}
