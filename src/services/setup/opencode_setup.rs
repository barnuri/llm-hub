use std::path::{Path, PathBuf};

use jsonc_parser::ParseOptions;
use jsonc_parser::cst::CstRootNode;

use super::json_config::JsonConfig;
use super::setup_plan::{SetupOutcome, SetupPlan};
use crate::configs::OpencodeContextCaps;
use crate::services::launch::hub_endpoint::HubEndpoint;
use crate::services::launch::opencode_launcher::OpencodeLauncher;
use crate::services::opencode_catalog::{self, SOURCE_VAR};

/// Points the shared `OpenCode` service at the hub catalog. The catalog carries the models and the
/// hub address, and `service.json` carries the catalog URL and the key, so the user config needs
/// no `llm-hub` entry. Setup removes the provider block that older versions wrote there.
#[derive(Debug)]
pub struct OpencodeSetup;

impl OpencodeSetup {
    const CONFIG_FILES: [&str; 2] = ["opencode.json", "opencode.jsonc"];
    const SERVICE_FILE: &str = "service.json";
    const PROVIDER_ID: &str = "llm-hub";

    /// # Errors
    /// Returns a message when a context cap setting is invalid, or a config file cannot be resolved,
    /// read or parsed.
    pub fn plan(
        lookup: impl Fn(&str) -> Option<String>,
        endpoint: &HubEndpoint,
    ) -> Result<SetupOutcome, String> {
        let directory = OpencodeLauncher::config_dir(&lookup)
            .ok_or("cannot find an opencode config dir: set HOME or XDG_CONFIG_HOME")?;
        let mut plans = vec![Self::service_plan(&directory, &lookup, endpoint)?];
        for name in Self::CONFIG_FILES {
            if let Some(plan) = Self::provider_cleanup(&directory.join(name), name)? {
                plans.push(plan);
            }
        }
        Ok(SetupOutcome::WriteMany(plans))
    }

    /// The `OPENCODE_MODELS_URL` that setup saves, with the input window cap from the setup environment.
    ///
    /// # Errors
    /// Returns a message when a context cap setting is invalid.
    pub fn catalog_source(
        lookup: impl Fn(&str) -> Option<String>,
        endpoint: &HubEndpoint,
    ) -> Result<String, String> {
        let caps = OpencodeContextCaps::from_lookup(lookup)?;
        Ok(opencode_catalog::source_url(endpoint.url(), &caps))
    }

    fn service_plan(
        directory: &Path,
        lookup: impl Fn(&str) -> Option<String>,
        endpoint: &HubEndpoint,
    ) -> Result<SetupPlan, String> {
        let path = Self::resolve_link(directory.join(Self::SERVICE_FILE))?;
        let existing = SetupPlan::read_existing(&path)?;
        let mut config = JsonConfig::parse_object(existing.as_deref(), Self::SERVICE_FILE)?;
        if config.get("env").is_some_and(|value| !value.is_object()) {
            return Err(format!("{} env is not a JSON object", Self::SERVICE_FILE));
        }
        let env = JsonConfig::object_entry(&mut config, "env")?;
        env.insert(
            SOURCE_VAR.into(),
            Self::catalog_source(lookup, endpoint)?.into(),
        );
        env.insert(HubEndpoint::api_key_var().into(), endpoint.api_key().into());
        Ok(SetupPlan {
            path,
            content: JsonConfig::render(config)?,
        })
    }

    /// Removes the `llm-hub` provider block from one user config, keeping comments and other settings.
    /// A missing file, or one without the block, needs no write.
    fn provider_cleanup(path: &Path, label: &str) -> Result<Option<SetupPlan>, String> {
        if !path.exists() && !path.is_symlink() {
            return Ok(None);
        }
        let path = Self::resolve_link(path.to_path_buf())?;
        let Some(text) = SetupPlan::read_existing(&path)? else {
            return Ok(None);
        };
        let root = CstRootNode::parse(&text, &ParseOptions::default())
            .map_err(|error| format!("{label} is not valid JSON: {error}"))?;
        let object = root
            .object_value()
            .ok_or_else(|| format!("{label} is not a JSON object"))?;
        let Some(providers) = object.get("provider") else {
            return Ok(None);
        };
        let providers_object = providers
            .value()
            .and_then(|value| value.as_object())
            .ok_or_else(|| format!("{label} provider is not a JSON object"))?;
        let Some(hub) = providers_object.get(Self::PROVIDER_ID) else {
            return Ok(None);
        };
        hub.remove();
        if providers_object.properties().is_empty() {
            providers.remove();
        }
        Ok(Some(SetupPlan {
            path,
            content: root.to_string(),
        }))
    }

    fn resolve_link(path: PathBuf) -> Result<PathBuf, String> {
        if !path.is_symlink() {
            return Ok(path);
        }
        path.canonicalize()
            .map_err(|error| format!("cannot resolve {}: {error}", path.display()))
    }
}

#[cfg(test)]
mod tests {
    use serde_json::Value;

    use super::*;

    fn endpoint() -> HubEndpoint {
        HubEndpoint::from_lookup(|_| None)
    }

    fn lookup(dir: &Path) -> impl Fn(&str) -> Option<String> {
        let dir = dir.to_string_lossy().into_owned();
        move |name| (name == "XDG_CONFIG_HOME").then(|| dir.clone())
    }

    fn apply(dir: &Path) -> String {
        OpencodeSetup::plan(lookup(dir), &endpoint())
            .unwrap()
            .apply(false)
            .unwrap()
    }

    fn service(dir: &Path) -> Value {
        serde_json::from_str(&std::fs::read_to_string(dir.join("opencode/service.json")).unwrap())
            .unwrap()
    }

    #[test]
    fn a_new_setup_writes_only_the_service_environment() {
        let dir = tempfile::tempdir().unwrap();

        apply(dir.path());

        let env = &service(dir.path())["env"];
        assert_eq!(
            env["OPENCODE_MODELS_URL"],
            "http://localhost:8888/api/opencode"
        );
        assert_eq!(env["LLM_HUB_API_KEY"], "llm-hub");
        assert!(!dir.path().join("opencode/opencode.json").exists());
        assert!(!dir.path().join("opencode/opencode.jsonc").exists());
    }

    #[test]
    fn the_service_keeps_its_other_settings_and_a_rerun_changes_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("opencode/service.json");
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, r#"{"port":1234,"env":{"EXISTING":"keep"}}"#).unwrap();

        apply(dir.path());
        let second = apply(dir.path());

        let config = service(dir.path());
        assert_eq!(config["port"], 1234);
        assert_eq!(config["env"]["EXISTING"], "keep");
        assert!(
            second
                .lines()
                .all(|line| line.contains("already up to date"))
        );
    }

    #[test]
    fn setup_saves_the_window_cap_in_the_catalog_url() {
        let dir = tempfile::tempdir().unwrap();
        let base = lookup(dir.path());
        let with_cap = |name: &str| {
            (name == "LLM_HUB_OPENCODE_WINDOW_CAP")
                .then(|| "200000".to_string())
                .or_else(|| base(name))
        };

        OpencodeSetup::plan(with_cap, &endpoint())
            .unwrap()
            .apply(false)
            .unwrap();

        assert_eq!(
            service(dir.path())["env"]["OPENCODE_MODELS_URL"],
            "http://localhost:8888/api/opencode/window-cap/200000"
        );
        assert!(
            OpencodeSetup::catalog_source(
                |name| (name == "LLM_HUB_OPENCODE_WINDOW_CAP").then(|| "0".into()),
                &endpoint()
            )
            .is_err()
        );
    }

    #[test]
    fn the_old_provider_block_is_removed_and_everything_else_stays() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("opencode/opencode.jsonc");
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(
            &path,
            "{\n  // keep this comment\n  \"model\": \"llm-hub/hub/smart-auto-balance\",\n  \"provider\": {\n    \"other\": {\"name\": \"Other\"},\n    \"llm-hub\": {\"options\": {\"baseURL\": \"http://h/v1\"}},\n  },\n}\n",
        )
        .unwrap();

        apply(dir.path());

        let text = std::fs::read_to_string(&path).unwrap();
        assert!(text.contains("// keep this comment"));
        assert!(text.contains("\"model\": \"llm-hub/hub/smart-auto-balance\""));
        assert!(text.contains("\"other\""));
        assert!(!text.contains("baseURL"));
    }

    #[test]
    fn an_empty_provider_object_goes_with_the_block_in_both_config_files() {
        let dir = tempfile::tempdir().unwrap();
        let directory = dir.path().join("opencode");
        std::fs::create_dir_all(&directory).unwrap();
        for name in ["opencode.json", "opencode.jsonc"] {
            std::fs::write(
                directory.join(name),
                r#"{"theme": "x", "provider": {"llm-hub": {"name": "llm-hub"}}}"#,
            )
            .unwrap();
        }

        apply(dir.path());

        for name in ["opencode.json", "opencode.jsonc"] {
            let text = std::fs::read_to_string(directory.join(name)).unwrap();
            assert!(text.contains("\"theme\""), "{name}: {text}");
            assert!(!text.contains("provider"), "{name}: {text}");
        }
    }

    #[test]
    fn configs_without_the_block_are_not_rewritten() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("opencode/opencode.jsonc");
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        for text in ["{\"theme\": \"x\"}", "{\"provider\": {\"other\": {}}}"] {
            std::fs::write(&path, text).unwrap();

            let outcome = OpencodeSetup::plan(lookup(dir.path()), &endpoint()).unwrap();

            let SetupOutcome::WriteMany(plans) = outcome else {
                panic!("expected file writes");
            };
            assert_eq!(plans.len(), 1, "only service.json for {text}");
        }
    }

    #[cfg(unix)]
    #[test]
    fn linked_configs_are_edited_at_their_targets() {
        let dir = tempfile::tempdir().unwrap();
        let directory = dir.path().join("opencode");
        std::fs::create_dir_all(&directory).unwrap();
        let config = dir.path().join("settings.jsonc");
        let service_target = dir.path().join("service-settings.json");
        std::fs::write(&config, r#"{"provider": {"llm-hub": {}}, "theme": "x"}"#).unwrap();
        std::fs::write(&service_target, "{}").unwrap();
        std::os::unix::fs::symlink("../settings.jsonc", directory.join("opencode.jsonc")).unwrap();
        std::os::unix::fs::symlink("../service-settings.json", directory.join("service.json"))
            .unwrap();

        apply(dir.path());

        assert!(directory.join("opencode.jsonc").is_symlink());
        assert!(directory.join("service.json").is_symlink());
        assert!(
            !std::fs::read_to_string(&config)
                .unwrap()
                .contains("llm-hub")
        );
        assert!(
            std::fs::read_to_string(&service_target)
                .unwrap()
                .contains("OPENCODE_MODELS_URL")
        );
    }

    #[cfg(unix)]
    #[test]
    fn broken_config_symlinks_are_not_replaced() {
        let dir = tempfile::tempdir().unwrap();
        let directory = dir.path().join("opencode");
        std::fs::create_dir_all(&directory).unwrap();
        let link = directory.join("opencode.jsonc");
        std::os::unix::fs::symlink("../missing.jsonc", &link).unwrap();

        let error = OpencodeSetup::plan(lookup(dir.path()), &endpoint()).unwrap_err();

        assert!(error.starts_with("cannot resolve"));
        assert!(link.is_symlink());
    }

    #[test]
    fn invalid_configs_stop_setup_and_stay_untouched() {
        let dir = tempfile::tempdir().unwrap();
        let directory = dir.path().join("opencode");
        std::fs::create_dir_all(&directory).unwrap();
        let config = directory.join("opencode.jsonc");
        for text in ["{ invalid", "[1, 2]", "{\"provider\": false}"] {
            std::fs::write(&config, text).unwrap();

            assert!(OpencodeSetup::plan(lookup(dir.path()), &endpoint()).is_err());
            assert_eq!(std::fs::read_to_string(&config).unwrap(), text);
        }
        std::fs::remove_file(&config).unwrap();
        std::fs::write(directory.join("service.json"), r#"{"env":false}"#).unwrap();
        assert!(OpencodeSetup::plan(lookup(dir.path()), &endpoint()).is_err());
    }

    #[test]
    fn no_config_dir_is_an_error() {
        let error = OpencodeSetup::plan(|_| None, &endpoint()).unwrap_err();

        assert!(error.starts_with("cannot find an opencode config dir"));
    }
}
