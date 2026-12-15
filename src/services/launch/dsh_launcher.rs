use super::hub_endpoint::HubEndpoint;
use crate::schemas::launch::launch_args::LaunchArgs;
use crate::schemas::launch::launch_spec::LaunchSpec;

/// Launches `DeepSeek` Harness (`dsh`) with the hub as its direct `DeepSeek` route: the route reads
/// `DEEPSEEK_BASE_URL` and `DEEPSEEK_API_KEY` from the environment
/// (github.com/deepseek-ai/deepseek-harness, docs/user/guide/providers.md, read 2026-12-15).
/// `dsh` has no `--model` flag, so every argument is passed through as given.
#[derive(Debug)]
pub struct DshLauncher;

impl DshLauncher {
    #[must_use]
    pub fn spec(endpoint: &HubEndpoint, args: LaunchArgs) -> LaunchSpec {
        let mut passthrough: Vec<String> = Vec::new();
        if let Some(first) = args.model() {
            passthrough.push(first.to_string());
        }
        passthrough.extend(args.into_passthrough());
        LaunchSpec::new("dsh")
            .env("DEEPSEEK_BASE_URL", endpoint.v1_url())
            .env("DEEPSEEK_API_KEY", endpoint.api_key())
            .args(passthrough)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sets_the_deepseek_env_and_passes_every_argument() {
        let endpoint = HubEndpoint::from_lookup(|name| match name {
            "LLM_HUB_URL" => Some("http://hub:8410/".into()),
            "LLM_HUB_API_KEY" => Some("secret".into()),
            _ => None,
        });

        let spec = DshLauncher::spec(&endpoint, LaunchArgs::from_strs(&["--json", "task"]));

        assert_eq!(spec.program(), "dsh");
        assert_eq!(spec.argv(), ["--json", "task"]);
        assert_eq!(
            spec.env_value("DEEPSEEK_BASE_URL"),
            Some("http://hub:8410/v1")
        );
        assert_eq!(spec.env_value("DEEPSEEK_API_KEY"), Some("secret"));
    }
}
