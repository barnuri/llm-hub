use jsonc_parser::ParseOptions;
use jsonc_parser::cst::{CstInputValue, CstObject, CstRootNode};
use serde_json::{Value, json};

use super::json_config::JsonConfig;
use super::setup_plan::{SetupOutcome, SetupPlan};
use crate::configs::OpencodeContextCaps;
use crate::schemas::launch::hub_model::HubModel;
use crate::services::launch::hub_endpoint::HubEndpoint;
use crate::services::launch::opencode_launcher::OpencodeLauncher;
use crate::services::opencode_catalog::{self, SOURCE_VAR};

/// Saves the hub connection and the shared service's native catalog source without replacing links.
#[derive(Debug)]
pub struct OpencodeSetup;

impl OpencodeSetup {
    const SCHEMA: &str = "https://opencode.ai/config.json";
    const FILE: &str = "opencode.json";
    const JSONC_FILE: &str = "opencode.jsonc";
    const PROVIDER_ID: &str = "llm-hub";

    /// # Errors
    /// Returns a message when the catalog is empty, a context cap is invalid, or the existing
    /// config cannot be read or parsed.
    pub fn plan(
        lookup: impl Fn(&str) -> Option<String>,
        endpoint: &HubEndpoint,
        catalog: &[HubModel],
    ) -> Result<SetupOutcome, String> {
        if catalog.is_empty() {
            return Err("the hub lists no models, so there is nothing to configure".to_string());
        }
        let caps = OpencodeContextCaps::from_lookup(&lookup)?;
        let directory = OpencodeLauncher::config_dir(&lookup)
            .ok_or("cannot find an opencode config dir: set HOME or XDG_CONFIG_HOME")?;
        let json = directory.join(Self::FILE);
        let jsonc = directory.join(Self::JSONC_FILE);
        let (mut path, label) =
            if !json.exists() && !json.is_symlink() && (jsonc.exists() || jsonc.is_symlink()) {
                (jsonc, Self::JSONC_FILE)
            } else {
                (json, Self::FILE)
            };
        path = Self::resolve_link(path)?;
        let existing = SetupPlan::read_existing(&path)?;
        let mut config = OpencodeLauncher::persistent_config(endpoint, &[], &caps);
        if let Some(provider) = config["provider"][Self::PROVIDER_ID].as_object_mut() {
            provider.remove("models");
        }
        let content = Self::render(existing.as_deref(), &config, label)?;
        let service = Self::resolve_link(directory.join("service.json"))?;
        let service_existing = SetupPlan::read_existing(&service)?;
        let mut service_config =
            JsonConfig::parse_object(service_existing.as_deref(), "service.json")?;
        if service_config
            .get("env")
            .is_some_and(|value| !value.is_object())
        {
            return Err("service.json env is not a JSON object".into());
        }
        JsonConfig::object_entry(&mut service_config, "env")?.insert(
            SOURCE_VAR.into(),
            json!(Self::catalog_source(&lookup, endpoint)?),
        );
        Ok(SetupOutcome::WriteMany(vec![
            SetupPlan {
                path: service,
                content: JsonConfig::render(service_config)?,
            },
            SetupPlan { path, content },
        ]))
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

    fn resolve_link(path: std::path::PathBuf) -> Result<std::path::PathBuf, String> {
        if !path.is_symlink() {
            return Ok(path);
        }
        path.canonicalize()
            .map_err(|error| format!("cannot resolve {}: {error}", path.display()))
    }

    fn render(existing: Option<&str>, config: &Value, label: &str) -> Result<String, String> {
        let root = CstRootNode::parse(existing.unwrap_or("{}"), &ParseOptions::default())
            .map_err(|error| format!("{label} is not valid JSON: {error}"))?;
        let object = root
            .object_value_or_create()
            .ok_or_else(|| format!("{label} is not a JSON object"))?;
        let previous = object
            .to_serde_value()
            .ok_or_else(|| format!("{label} cannot be read as JSON"))?;
        if previous
            .get("provider")
            .is_some_and(|value| !value.is_object())
        {
            return Err(format!("{label} provider is not a JSON object"));
        }
        if previous.get("$schema").is_none() {
            Self::set(&object, "$schema", &json!(Self::SCHEMA));
        }
        let mut enabled = previous["enabled_providers"]
            .as_array()
            .cloned()
            .unwrap_or_default();
        if !enabled.iter().any(|id| id == Self::PROVIDER_ID) {
            enabled.push(json!(Self::PROVIDER_ID));
        }
        Self::set(&object, "enabled_providers", &Value::Array(enabled));
        Self::set(&object, "small_model", &config["small_model"]);
        let providers = object.object_value_or_set("provider");
        Self::set(
            &providers,
            Self::PROVIDER_ID,
            &config["provider"][Self::PROVIDER_ID],
        );
        object.ensure_multiline();
        let mut content = root.to_string();
        if !content.ends_with('\n') {
            content.push('\n');
        }
        Ok(content)
    }

    fn set(object: &CstObject, key: &str, value: &Value) {
        if let Some(property) = object.get(key) {
            if property
                .value()
                .and_then(|node| node.to_serde_value())
                .as_ref()
                != Some(value)
            {
                property.set_value(Self::input(value));
            }
        } else {
            object.append(key, Self::input(value));
        }
    }

    fn input(value: &Value) -> CstInputValue {
        match value {
            Value::Null => CstInputValue::Null,
            Value::Bool(value) => CstInputValue::Bool(*value),
            Value::Number(value) => CstInputValue::Number(value.to_string()),
            Value::String(value) => CstInputValue::String(value.clone()),
            Value::Array(values) => CstInputValue::Array(values.iter().map(Self::input).collect()),
            Value::Object(values) => CstInputValue::Object(
                values
                    .iter()
                    .map(|(key, value)| (key.clone(), Self::input(value)))
                    .collect(),
            ),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn endpoint() -> HubEndpoint {
        HubEndpoint::from_lookup(|_| None)
    }

    fn lookup(dir: &std::path::Path) -> impl Fn(&str) -> Option<String> {
        let dir = dir.to_string_lossy().into_owned();
        move |name| (name == "XDG_CONFIG_HOME").then(|| dir.clone())
    }

    fn written(outcome: SetupOutcome) -> SetupPlan {
        match outcome {
            SetupOutcome::Write(plan) => plan,
            SetupOutcome::WriteMany(mut plans) => plans.pop().unwrap(),
            SetupOutcome::Manual(_) => panic!("expected a file"),
        }
    }

    #[test]
    fn a_new_config_holds_the_provider_and_the_schema() {
        let dir = tempfile::tempdir().unwrap();
        let catalog = [HubModel::new("copilot/auto", None)];

        let plan = written(OpencodeSetup::plan(lookup(dir.path()), &endpoint(), &catalog).unwrap());

        assert_eq!(plan.path, dir.path().join("opencode/opencode.json"));
        let config: Value = serde_json::from_str(&plan.content).unwrap();
        assert_eq!(config["$schema"], "https://opencode.ai/config.json");
        assert_eq!(config["enabled_providers"], json!(["llm-hub"]));
        assert_eq!(config["small_model"], "llm-hub/hub/smart-auto-fast");
        assert_eq!(
            config["provider"]["llm-hub"]["options"],
            json!({"baseURL": "http://localhost:8888/v1", "apiKey": "llm-hub"})
        );
        assert!(config["provider"]["llm-hub"].get("models").is_none());
    }

    #[test]
    fn unrelated_keys_and_other_providers_stay() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("opencode/opencode.json");
        std::fs::create_dir_all(file.parent().unwrap()).unwrap();
        std::fs::write(
            &file,
            r#"{"theme": "tokyo", "provider": {"other": {"name": "o"}, "llm-hub": {"stale": 1}}}"#,
        )
        .unwrap();
        let catalog = [HubModel::new("copilot/auto", None)];

        let plan = written(OpencodeSetup::plan(lookup(dir.path()), &endpoint(), &catalog).unwrap());

        let config: Value = serde_json::from_str(&plan.content).unwrap();
        assert_eq!(config["theme"], "tokyo");
        assert_eq!(config["provider"]["other"], json!({"name": "o"}));
        assert!(config["provider"]["llm-hub"].get("stale").is_none());
    }

    #[test]
    fn running_on_its_own_output_changes_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let catalog = [HubModel::new("copilot/auto", None)];
        let first =
            written(OpencodeSetup::plan(lookup(dir.path()), &endpoint(), &catalog).unwrap());
        first.apply(false).unwrap();

        let second =
            written(OpencodeSetup::plan(lookup(dir.path()), &endpoint(), &catalog).unwrap());

        assert_eq!(first.content, second.content);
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
        let catalog = [HubModel::new("example/model", None)];

        OpencodeSetup::plan(with_cap, &endpoint(), &catalog)
            .unwrap()
            .apply(false)
            .unwrap();
        let config: Value = serde_json::from_str(
            &std::fs::read_to_string(dir.path().join("opencode/service.json")).unwrap(),
        )
        .unwrap();

        assert_eq!(
            config["env"]["OPENCODE_MODELS_URL"],
            "http://localhost:8888/api/opencode/window-cap/200000"
        );
        assert_eq!(
            OpencodeSetup::catalog_source(with_cap, &endpoint()).unwrap(),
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
    fn discovery_persists_the_service_environment_and_keeps_other_settings() {
        let dir = tempfile::tempdir().unwrap();
        let service = dir.path().join("opencode/service.json");
        std::fs::create_dir_all(service.parent().unwrap()).unwrap();
        std::fs::write(&service, r#"{"port":1234,"env":{"EXISTING":"keep"}}"#).unwrap();
        let catalog = [HubModel::new("example/model", None)];

        let outcome = OpencodeSetup::plan(lookup(dir.path()), &endpoint(), &catalog).unwrap();
        outcome.apply(false).unwrap();
        let config: Value =
            serde_json::from_str(&std::fs::read_to_string(&service).unwrap()).unwrap();

        assert_eq!(config["port"], 1234);
        assert_eq!(config["env"]["EXISTING"], "keep");
        assert_eq!(
            config["env"]["OPENCODE_MODELS_URL"],
            "http://localhost:8888/api/opencode"
        );
        assert!(
            outcome
                .apply(false)
                .unwrap()
                .lines()
                .all(|line| line.contains("already up to date"))
        );
    }

    #[test]
    fn an_invalid_service_environment_does_not_change_the_opencode_config() {
        let dir = tempfile::tempdir().unwrap();
        let directory = dir.path().join("opencode");
        std::fs::create_dir_all(&directory).unwrap();
        std::fs::write(directory.join("opencode.jsonc"), "{}").unwrap();
        std::fs::write(directory.join("service.json"), r#"{"env":false}"#).unwrap();
        let catalog = [HubModel::new("example/model", None)];

        assert!(OpencodeSetup::plan(lookup(dir.path()), &endpoint(), &catalog).is_err());
        assert_eq!(
            std::fs::read_to_string(directory.join("opencode.jsonc")).unwrap(),
            "{}"
        );
    }

    #[cfg(unix)]
    #[test]
    fn discovery_preserves_the_service_config_symlink() {
        let dir = tempfile::tempdir().unwrap();
        let directory = dir.path().join("opencode");
        std::fs::create_dir_all(&directory).unwrap();
        let target = dir.path().join("service-settings.json");
        std::fs::write(&target, "{}").unwrap();
        let link = directory.join("service.json");
        std::os::unix::fs::symlink("../service-settings.json", &link).unwrap();
        let catalog = [HubModel::new("example/model", None)];

        OpencodeSetup::plan(lookup(dir.path()), &endpoint(), &catalog)
            .unwrap()
            .apply(false)
            .unwrap();

        assert!(link.is_symlink());
        assert!(
            std::fs::read_to_string(target)
                .unwrap()
                .contains("OPENCODE_MODELS_URL")
        );
    }

    #[test]
    fn an_empty_catalog_is_an_error() {
        let dir = tempfile::tempdir().unwrap();

        assert!(OpencodeSetup::plan(lookup(dir.path()), &endpoint(), &[]).is_err());
    }

    #[test]
    fn a_broken_existing_config_is_an_error_and_stays_untouched() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("opencode/opencode.json");
        std::fs::create_dir_all(file.parent().unwrap()).unwrap();
        std::fs::write(&file, "{ // comment").unwrap();
        let catalog = [HubModel::new("copilot/auto", None)];

        let error = OpencodeSetup::plan(lookup(dir.path()), &endpoint(), &catalog).unwrap_err();

        assert!(error.starts_with("opencode.json is not valid JSON"));
        assert_eq!(std::fs::read_to_string(&file).unwrap(), "{ // comment");
    }

    #[test]
    fn no_config_dir_is_an_error() {
        let catalog = [HubModel::new("copilot/auto", None)];

        let error = OpencodeSetup::plan(|_| None, &endpoint(), &catalog).unwrap_err();

        assert!(error.starts_with("cannot find an opencode config dir"));
    }

    #[test]
    fn an_invalid_context_cap_setting_is_an_error() {
        let dir = tempfile::tempdir().unwrap();
        let base = lookup(dir.path());
        let catalog = [HubModel::new("copilot/auto", None)];

        let error = OpencodeSetup::plan(
            |name| {
                if name == "LLM_HUB_OPENCODE_CONTEXT_CAPS" {
                    Some("copilot/auto".to_string())
                } else {
                    base(name)
                }
            },
            &endpoint(),
            &catalog,
        )
        .unwrap_err();

        assert!(error.starts_with("LLM_HUB_OPENCODE_CONTEXT_CAPS entry"));
    }

    #[test]
    fn existing_jsonc_keeps_comments_settings_and_other_enabled_providers() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("opencode/opencode.jsonc");
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, "{\n  // keep this setting\n  \"warming\": true,\n  \"enabled_providers\": [\"other\", \"hub\"],\n  \"provider\": {\"other\": {\"name\": \"Other\"}},\n}\n").unwrap();
        let catalog = [HubModel::new("example/model", None)];

        let first =
            written(OpencodeSetup::plan(lookup(dir.path()), &endpoint(), &catalog).unwrap());
        assert_eq!(first.path, path);
        first.apply(false).unwrap();
        let config = CstRootNode::parse(&first.content, &ParseOptions::default())
            .unwrap()
            .to_serde_value()
            .unwrap();
        assert!(first.content.contains("// keep this setting"));
        assert_eq!(config["warming"], true);
        assert_eq!(
            config["enabled_providers"],
            json!(["other", "hub", "llm-hub"])
        );
        assert_eq!(config["provider"]["other"]["name"], "Other");
        assert!(config["provider"]["llm-hub"].get("models").is_none());
        assert!(!dir.path().join("opencode/opencode.json").exists());
        let second =
            written(OpencodeSetup::plan(lookup(dir.path()), &endpoint(), &catalog).unwrap());
        assert_eq!(first.content, second.content);
    }

    #[test]
    fn json_takes_precedence_when_both_config_files_exist() {
        let dir = tempfile::tempdir().unwrap();
        let directory = dir.path().join("opencode");
        std::fs::create_dir_all(&directory).unwrap();
        std::fs::write(directory.join("opencode.json"), "{}").unwrap();
        std::fs::write(directory.join("opencode.jsonc"), "{}").unwrap();
        let catalog = [HubModel::new("example/model", None)];

        let plan = written(OpencodeSetup::plan(lookup(dir.path()), &endpoint(), &catalog).unwrap());

        assert_eq!(plan.path, directory.join("opencode.json"));
    }

    #[cfg(unix)]
    #[test]
    fn setup_updates_a_symlink_target_and_preserves_the_link() {
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("settings.jsonc");
        let directory = dir.path().join("opencode");
        std::fs::create_dir_all(&directory).unwrap();
        std::fs::write(&target, "{\n  // linked settings\n  \"warming\": true\n}").unwrap();
        let link = directory.join("opencode.jsonc");
        std::os::unix::fs::symlink("../settings.jsonc", &link).unwrap();
        let catalog = [HubModel::new("example/model", None)];

        let plan = written(OpencodeSetup::plan(lookup(dir.path()), &endpoint(), &catalog).unwrap());
        plan.apply(false).unwrap();

        assert!(link.is_symlink());
        assert_eq!(plan.path, target.canonicalize().unwrap());
        assert!(
            std::fs::read_to_string(&target)
                .unwrap()
                .contains("llm-hub")
        );
        assert!(
            std::fs::read_to_string(&target)
                .unwrap()
                .contains("// linked settings")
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
        let catalog = [HubModel::new("example/model", None)];

        let error = OpencodeSetup::plan(lookup(dir.path()), &endpoint(), &catalog).unwrap_err();

        assert!(error.starts_with("cannot resolve"));
        assert!(link.is_symlink());
        assert!(!dir.path().join("missing.jsonc").exists());
    }

    #[test]
    fn invalid_or_non_object_jsonc_is_not_modified() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("opencode/opencode.jsonc");
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        let catalog = [HubModel::new("example/model", None)];
        for text in ["{ invalid", "[1, 2]", "{\"provider\": false}"] {
            std::fs::write(&path, text).unwrap();

            assert!(OpencodeSetup::plan(lookup(dir.path()), &endpoint(), &catalog).is_err());
            assert_eq!(text, std::fs::read_to_string(&path).unwrap());
        }
    }

    #[test]
    fn jsonc_value_edits_preserve_all_json_value_types() {
        let root = CstRootNode::parse("{}", &ParseOptions::default()).unwrap();
        let object = root.object_value().unwrap();
        let value = json!({"values": [null, true, 1, 1.5, "a"], "nested": {}});

        OpencodeSetup::set(&object, "value", &value);
        assert_eq!(root.to_serde_value().unwrap()["value"], value);
        OpencodeSetup::set(&object, "value", &value);
        OpencodeSetup::set(&object, "value", &json!({"changed": true}));

        assert_eq!(
            root.to_serde_value().unwrap()["value"],
            json!({"changed": true})
        );
    }
}
