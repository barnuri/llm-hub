use super::hub_endpoint::HubEndpoint;
use crate::schemas::launch::launch_args::LaunchArgs;
use crate::schemas::launch::launch_spec::LaunchSpec;

/// Launches an OpenAI-compatible coding harness through the hub.
#[derive(Debug)]
pub struct OpenAiLauncher;

impl OpenAiLauncher {
    #[must_use]
    pub fn aider(endpoint: &HubEndpoint, args: LaunchArgs) -> LaunchSpec {
        let model = args.model().unwrap_or("hub/smart-auto-balance");
        LaunchSpec::new("aider")
            .env("OPENAI_API_KEY", endpoint.api_key())
            .env("OPENAI_BASE_URL", endpoint.v1_url())
            .arg("--model")
            .arg(model)
            .args(args.into_passthrough())
    }

    #[must_use]
    pub fn goose(endpoint: &HubEndpoint, args: LaunchArgs) -> LaunchSpec {
        let (model, passthrough) = if matches!(args.model(), Some("run" | "session" | "configure"))
        {
            (
                "hub/smart-auto-balance".to_string(),
                vec![args.model().unwrap_or_default().to_string()]
                    .into_iter()
                    .chain(args.into_passthrough())
                    .collect(),
            )
        } else {
            let model = args.model().unwrap_or("hub/smart-auto-balance").to_string();
            (model, args.into_passthrough())
        };
        LaunchSpec::new("goose")
            .env("GOOSE_PROVIDER__TYPE", "openai")
            .env("GOOSE_PROVIDER__HOST", endpoint.v1_url())
            .env("GOOSE_PROVIDER__API_KEY", endpoint.api_key())
            .env("GOOSE_MODEL", model)
            .args(passthrough)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn endpoint() -> HubEndpoint {
        HubEndpoint::from_lookup(|name| match name {
            "LLM_HUB_URL" => Some("http://hub:8410/".into()),
            "LLM_HUB_API_KEY" => Some("secret".into()),
            _ => None,
        })
    }

    #[test]
    fn aider_sets_openai_connection_and_model() {
        let spec = OpenAiLauncher::aider(
            &endpoint(),
            LaunchArgs::from_strs(&["kilo/kilo-auto/free", "--yes"]),
        );

        assert_eq!(spec.program(), "aider");
        assert_eq!(
            spec.env_value("OPENAI_BASE_URL"),
            Some("http://hub:8410/v1")
        );
        assert_eq!(spec.env_value("OPENAI_API_KEY"), Some("secret"));
        assert_eq!(spec.argv(), ["--model", "kilo/kilo-auto/free", "--yes"]);
    }

    #[test]
    fn goose_sets_provider_overrides_and_keeps_arguments() {
        let spec = OpenAiLauncher::goose(
            &endpoint(),
            LaunchArgs::from_strs(&["copilot-free/gpt-4.1", "run"]),
        );

        assert_eq!(spec.program(), "goose");
        assert_eq!(spec.env_value("GOOSE_PROVIDER__TYPE"), Some("openai"));
        assert_eq!(
            spec.env_value("GOOSE_PROVIDER__HOST"),
            Some("http://hub:8410/v1")
        );
        assert_eq!(spec.env_value("GOOSE_PROVIDER__API_KEY"), Some("secret"));
        assert_eq!(spec.env_value("GOOSE_MODEL"), Some("copilot-free/gpt-4.1"));
        assert_eq!(spec.argv(), ["run"]);
    }

    #[test]
    fn model_defaults_to_balance() {
        let aider = OpenAiLauncher::aider(&endpoint(), LaunchArgs::from_strs(&["--yes"]));
        let goose = OpenAiLauncher::goose(&endpoint(), LaunchArgs::from_strs(&["run"]));

        assert_eq!(aider.argv(), ["--model", "hub/smart-auto-balance", "--yes"]);
        assert_eq!(
            goose.env_value("GOOSE_MODEL"),
            Some("hub/smart-auto-balance")
        );
        assert_eq!(goose.argv(), ["run"]);
    }
}
