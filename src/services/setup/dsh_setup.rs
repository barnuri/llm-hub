use super::config_paths::ConfigPaths;
use super::marked_block::MarkedBlock;
use super::setup_plan::SetupOutcome;
use crate::services::launch::hub_endpoint::HubEndpoint;

/// `llm-hub setup dsh`: `DEEPSEEK_BASE_URL` and `DEEPSEEK_API_KEY` in `$DSH_HOME/.env` (default
/// `~/.dsh/.env`). The direct `DeepSeek` route reads them from the environment, then the working
/// directory `.env`, then this file (github.com/deepseek-ai/deepseek-harness, docs/user/guide/
/// providers.md, read 2026-12-15). A `.env` in the project directory wins over this file.
#[derive(Debug)]
pub struct DshSetup;

impl DshSetup {
    const FILE: &str = ".env";

    /// # Errors
    /// Returns a message when no config dir is known or the existing file cannot be read.
    pub fn plan(
        lookup: impl Fn(&str) -> Option<String>,
        endpoint: &HubEndpoint,
    ) -> Result<SetupOutcome, String> {
        let path = ConfigPaths::dir(lookup, "DSH_HOME", ".dsh")?.join(Self::FILE);
        let body = format!(
            "DEEPSEEK_BASE_URL={}\nDEEPSEEK_API_KEY={}",
            endpoint.v1_url(),
            endpoint.api_key()
        );
        MarkedBlock::outcome(&path, "dsh", &body)
    }

    /// # Errors
    /// Returns a message when no config dir is known or the file cannot be read.
    pub fn unplan(lookup: impl Fn(&str) -> Option<String>) -> Result<SetupOutcome, String> {
        MarkedBlock::removal(&ConfigPaths::dir(lookup, "DSH_HOME", ".dsh")?.join(Self::FILE))
    }

    /// # Errors
    /// Returns a message when no config dir is known or the file cannot be read.
    pub fn status(lookup: impl Fn(&str) -> Option<String>) -> Result<String, String> {
        MarkedBlock::status(&ConfigPaths::dir(lookup, "DSH_HOME", ".dsh")?.join(Self::FILE))
    }

    /// Printed after the write.
    #[must_use]
    pub fn notes() -> &'static str {
        "dsh has no --model flag: pick the hub model in the dsh profile settings. Remove other DEEPSEEK_* lines from the same .env, or the first one may win."
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dsh_home_gets_a_dotenv_block_with_the_hub_url_and_key() {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path().to_string_lossy().to_string();
        let endpoint = HubEndpoint::from_lookup(|name| {
            (name == "LLM_HUB_URL").then(|| "http://hub:8410".to_string())
        });

        let outcome =
            DshSetup::plan(|name| (name == "DSH_HOME").then(|| home.clone()), &endpoint).unwrap();
        outcome.apply(false).unwrap();
        outcome.apply(false).unwrap();

        let text = std::fs::read_to_string(dir.path().join(".env")).unwrap();
        assert!(text.contains("DEEPSEEK_BASE_URL=http://hub:8410/v1\n"));
        assert!(text.contains("DEEPSEEK_API_KEY=llm-hub\n"));
        assert_eq!(text.matches("# >>> llm-hub").count(), 1);
    }
    #[test]
    fn status_and_unplan_follow_the_block_in_the_dotenv() {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path().to_string_lossy().to_string();
        let lookup = |name: &str| (name == "DSH_HOME").then(|| home.clone());
        let endpoint = HubEndpoint::from_lookup(|_| None);

        assert!(
            DshSetup::status(lookup)
                .unwrap()
                .starts_with("not configured")
        );
        DshSetup::plan(lookup, &endpoint)
            .unwrap()
            .apply(false)
            .unwrap();
        assert!(DshSetup::status(lookup).unwrap().starts_with("configured"));
        DshSetup::unplan(lookup).unwrap().apply(false).unwrap();
        assert!(
            DshSetup::status(lookup)
                .unwrap()
                .starts_with("not configured")
        );
    }

    #[test]
    fn notes_say_dsh_has_no_model_flag() {
        assert!(DshSetup::notes().contains("no --model flag"));
    }
}
