use super::hub_endpoint::HubEndpoint;
use crate::schemas::launch::launch_args::LaunchArgs;
use crate::schemas::launch::launch_spec::LaunchSpec;

/// Launchers for the harnesses that take a custom OpenAI-compatible endpoint (read 2026-12-15):
/// Droid, Qwen Code, Kimi Code, Crush, Hermes and mini-swe-agent. The hub URL and key go in the
/// environment. Droid, Crush, Hermes and Kimi still read the provider that `llm-hub setup <name>`
/// wrote, because their docs show no flag or variable for the base URL.
#[derive(Debug)]
pub struct EndpointLaunchers;

impl EndpointLaunchers {
    const DEFAULT_MODEL: &'static str = "hub/smart-auto-balance";

    fn model(args: &LaunchArgs) -> String {
        args.model().unwrap_or(Self::DEFAULT_MODEL).to_string()
    }

    /// Passes the first positional word on when the harness has no model flag.
    fn passthrough(args: LaunchArgs) -> Vec<String> {
        let mut all: Vec<String> = args.model().map(str::to_string).into_iter().collect();
        all.extend(args.into_passthrough());
        all
    }

    /// `droid`: model `custom:llm-hub` is picked with `/model`.
    #[must_use]
    pub fn droid(endpoint: &HubEndpoint, args: LaunchArgs) -> LaunchSpec {
        LaunchSpec::new("droid")
            .env(HubEndpoint::api_key_var(), endpoint.api_key())
            .args(Self::passthrough(args))
    }

    /// `qwen`: `OPENAI_BASE_URL`, `OPENAI_API_KEY` and `OPENAI_MODEL`, no file needed.
    #[must_use]
    pub fn qwen(endpoint: &HubEndpoint, args: LaunchArgs) -> LaunchSpec {
        LaunchSpec::new("qwen")
            .env("OPENAI_BASE_URL", endpoint.v1_url())
            .env("OPENAI_API_KEY", endpoint.api_key())
            .env("OPENAI_MODEL", Self::model(&args))
            .args(args.into_passthrough())
    }

    /// `kimi`: `KIMI_BASE_URL`, `KIMI_API_KEY` and `KIMI_MODEL_NAME` override the provider.
    #[must_use]
    pub fn kimi(endpoint: &HubEndpoint, args: LaunchArgs) -> LaunchSpec {
        LaunchSpec::new("kimi")
            .env("KIMI_BASE_URL", endpoint.v1_url())
            .env("KIMI_API_KEY", endpoint.api_key())
            .env("KIMI_MODEL_NAME", Self::model(&args))
            .args(args.into_passthrough())
    }

    /// `crush`: the provider comes from `crush.json`, the key from the environment.
    #[must_use]
    pub fn crush(endpoint: &HubEndpoint, args: LaunchArgs) -> LaunchSpec {
        LaunchSpec::new("crush")
            .env(HubEndpoint::api_key_var(), endpoint.api_key())
            .args(Self::passthrough(args))
    }

    /// `hermes`: the endpoint comes from `config.yaml`; a named model becomes `-m`.
    #[must_use]
    pub fn hermes(endpoint: &HubEndpoint, args: LaunchArgs) -> LaunchSpec {
        let mut spec =
            LaunchSpec::new("hermes").env(HubEndpoint::api_key_var(), endpoint.api_key());
        if let Some(model) = args.model() {
            spec = spec.arg("-m").arg(model);
        }
        spec.args(args.into_passthrough())
    }

    /// `mini`: litellm's `openai/` provider with the hub as `OPENAI_API_BASE`.
    #[must_use]
    pub fn mini(endpoint: &HubEndpoint, args: LaunchArgs) -> LaunchSpec {
        LaunchSpec::new("mini")
            .env("OPENAI_API_BASE", endpoint.v1_url())
            .env("OPENAI_BASE_URL", endpoint.v1_url())
            .env("OPENAI_API_KEY", endpoint.api_key())
            .env("MSWEA_MODEL_NAME", format!("openai/{}", Self::model(&args)))
            .env("MSWEA_COST_TRACKING", "ignore_errors")
            .args(args.into_passthrough())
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
    fn qwen_sets_the_openai_env_and_the_named_model() {
        let spec = EndpointLaunchers::qwen(
            &endpoint(),
            LaunchArgs::from_strs(&["copilot/m", "-p", "hi"]),
        );

        assert_eq!(spec.program(), "qwen");
        assert_eq!(spec.argv(), ["-p", "hi"]);
        assert_eq!(
            spec.env_value("OPENAI_BASE_URL"),
            Some("http://hub:8410/v1")
        );
        assert_eq!(spec.env_value("OPENAI_API_KEY"), Some("secret"));
        assert_eq!(spec.env_value("OPENAI_MODEL"), Some("copilot/m"));
    }

    #[test]
    fn kimi_and_mini_use_their_documented_variables() {
        let kimi = EndpointLaunchers::kimi(&endpoint(), LaunchArgs::from_strs(&[]));
        assert_eq!(kimi.env_value("KIMI_BASE_URL"), Some("http://hub:8410/v1"));
        assert_eq!(
            kimi.env_value("KIMI_MODEL_NAME"),
            Some("hub/smart-auto-balance")
        );

        let mini = EndpointLaunchers::mini(&endpoint(), LaunchArgs::from_strs(&["groq/m"]));
        assert_eq!(mini.program(), "mini");
        assert_eq!(mini.env_value("MSWEA_MODEL_NAME"), Some("openai/groq/m"));
        assert_eq!(
            mini.env_value("OPENAI_API_BASE"),
            Some("http://hub:8410/v1")
        );
    }

    #[test]
    fn droid_crush_and_hermes_pass_the_key_and_their_arguments() {
        let droid = EndpointLaunchers::droid(&endpoint(), LaunchArgs::from_strs(&["exec", "task"]));
        assert_eq!(droid.argv(), ["exec", "task"]);
        assert_eq!(droid.env_value("LLM_HUB_API_KEY"), Some("secret"));

        let crush = EndpointLaunchers::crush(&endpoint(), LaunchArgs::from_strs(&["run"]));
        assert_eq!(crush.program(), "crush");
        assert_eq!(crush.env_value("LLM_HUB_API_KEY"), Some("secret"));

        let hermes =
            EndpointLaunchers::hermes(&endpoint(), LaunchArgs::from_strs(&["groq/m", "chat"]));
        assert_eq!(hermes.argv(), ["-m", "groq/m", "chat"]);
    }
}
