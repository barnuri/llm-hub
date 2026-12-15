use super::hub_endpoint::HubEndpoint;
use crate::schemas::launch::launch_args::LaunchArgs;
use crate::schemas::launch::launch_spec::LaunchSpec;

/// Launches Microsoft Freehand through its `openai-chat` provider against the hub.
///
/// Freehand has no sandbox and no approval prompt. Its authors say it pays off with frontier
/// models (<https://github.com/microsoft/FreeHand>, read 2026-12-15).
#[derive(Debug)]
pub struct FreehandLauncher;

impl FreehandLauncher {
    /// Freehand subcommands. A first argument that names one is not a model.
    const SUBCOMMANDS: [&'static str; 8] = [
        "web", "acp", "login", "sessions", "skills", "models", "mcp", "gc",
    ];

    /// Printed to stderr before each launch.
    pub const WARNING: &'static str = "warning: Freehand has no sandbox and asks nothing before a command runs. Its authors say it needs a frontier model; weaker or free models do better in a traditional harness.";

    #[must_use]
    pub fn spec(endpoint: &HubEndpoint, args: LaunchArgs) -> LaunchSpec {
        let (model, passthrough) = match args.model() {
            Some(first) if Self::SUBCOMMANDS.contains(&first) => {
                let first = first.to_string();
                let rest = args.into_passthrough();
                (
                    "hub/smart-auto-balance".to_string(),
                    std::iter::once(first).chain(rest).collect(),
                )
            }
            Some(model) => (model.to_string(), args.into_passthrough()),
            None => (
                "hub/smart-auto-balance".to_string(),
                args.into_passthrough(),
            ),
        };
        LaunchSpec::new("freehand")
            .env(HubEndpoint::api_key_var(), endpoint.api_key())
            .arg("--provider")
            .arg("openai-chat")
            .arg("--api-base")
            .arg(endpoint.v1_url())
            .arg("--api-key-env")
            .arg(HubEndpoint::api_key_var())
            .arg("--model")
            .arg(model)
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
    fn uses_openai_chat_with_the_hub_endpoint_and_key_variable() {
        let spec = FreehandLauncher::spec(
            &endpoint(),
            LaunchArgs::from_strs(&["copilot/m", "-p", "hi"]),
        );

        assert_eq!(spec.program(), "freehand");
        assert_eq!(
            spec.argv(),
            [
                "--provider",
                "openai-chat",
                "--api-base",
                "http://hub:8410/v1",
                "--api-key-env",
                "LLM_HUB_API_KEY",
                "--model",
                "copilot/m",
                "-p",
                "hi"
            ]
        );
        assert_eq!(spec.env_value("LLM_HUB_API_KEY"), Some("secret"));
    }

    #[test]
    fn without_a_model_it_uses_the_balance_alias() {
        let spec = FreehandLauncher::spec(&endpoint(), LaunchArgs::from_strs(&["-c"]));

        assert_eq!(spec.argv()[7], "hub/smart-auto-balance");
        assert_eq!(spec.argv()[8], "-c");
    }

    #[test]
    fn a_subcommand_is_not_taken_for_a_model() {
        let spec = FreehandLauncher::spec(&endpoint(), LaunchArgs::from_strs(&["web"]));

        assert_eq!(spec.argv()[7], "hub/smart-auto-balance");
        assert_eq!(spec.argv()[8], "web");
    }
}
