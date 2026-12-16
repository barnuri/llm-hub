pub mod agent_setup;
pub mod claude_setup;
pub mod codex_setup;
pub mod config_paths;
pub mod copilot_cli_setup;
pub mod crush_setup;
pub mod dsh_setup;
pub mod factory_setup;
pub mod freehand_setup;
pub mod grok_setup;
pub mod hermes_setup;
pub mod json_config;
pub mod json_harness;
pub mod kimi_setup;
pub mod marked_block;
pub mod mini_setup;
pub mod opencode_setup;
pub mod pi_setup;
pub mod qwen_setup;
pub mod setup_plan;

use self::agent_setup::AgentSetup;
use self::claude_setup::ClaudeSetup;
use self::codex_setup::CodexSetup;
use self::copilot_cli_setup::CopilotCliSetup;
use self::crush_setup::CrushSetup;
use self::dsh_setup::DshSetup;
use self::factory_setup::FactorySetup;
use self::freehand_setup::FreehandSetup;
use self::grok_setup::GrokSetup;
use self::hermes_setup::HermesSetup;
use self::kimi_setup::KimiSetup;
use self::mini_setup::MiniSetup;
use self::opencode_setup::OpencodeSetup;
use self::pi_setup::PiSetup;
use self::qwen_setup::QwenSetup;
use self::setup_plan::SetupOutcome;
use super::launch::harness::Harness;
use super::launch::hub_client::HubClient;
use super::launch::hub_endpoint::HubEndpoint;

/// What a `setup` command does to the harness config.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SetupAction {
    Setup,
    Unsetup,
    Status,
}

/// `llm-hub setup <harness> [--dry-run]`: writes the harness's own user config so it uses the
/// hub without `llm-hub <harness>`. `llm-hub unsetup <harness>` removes what setup wrote and
/// `llm-hub setup status <harness>` tells whether it is there.
#[derive(Debug, PartialEq, Eq)]
pub struct SetupCommand {
    pub harness: Harness,
    pub dry_run: bool,
    pub action: SetupAction,
}

impl SetupCommand {
    const USAGE: &str = "usage: llm-hub setup <aider|claude|cline|codex|goose|kilo|freehand|grok|dsh|droid|qwen|kimi|crush|hermes|mini|opencode|copilot-cli|pi> [--dry-run]\n       llm-hub unsetup <grok|dsh|droid|qwen|kimi|crush|hermes|mini> [--dry-run]\n       llm-hub setup status <grok|dsh|droid|qwen|kimi|crush|hermes|mini>";
    const DRY_RUN_FLAG: &str = "--dry-run";

    /// Reads the arguments after `llm-hub`. Returns `None` when the first one is not `setup`.
    ///
    /// # Errors
    /// Returns the usage line when the harness is missing or unknown, or a flag is unknown.
    pub fn parse(args: &[String]) -> Result<Option<Self>, String> {
        let mut action = match args.first().map(String::as_str) {
            Some("setup") => SetupAction::Setup,
            Some("unsetup") => SetupAction::Unsetup,
            _ => return Ok(None),
        };
        let mut harness = None;
        let mut dry_run = false;
        for arg in &args[1..] {
            if arg == "status" && action == SetupAction::Setup && harness.is_none() {
                action = SetupAction::Status;
            } else if arg == Self::DRY_RUN_FLAG {
                dry_run = true;
            } else if harness.is_none() {
                harness = Harness::from_command(arg);
                if harness.is_none() {
                    return Err(format!("unknown agent `{arg}`\n{}", Self::USAGE));
                }
            } else {
                return Err(format!("unexpected argument `{arg}`\n{}", Self::USAGE));
            }
        }
        let harness = harness.ok_or_else(|| Self::USAGE.to_string())?;
        Ok(Some(Self {
            harness,
            dry_run,
            action,
        }))
    }
}

/// Checks that the hub answers, then writes (or with `--dry-run`, shows) the harness config.
///
/// # Errors
/// Returns a message when the hub is unreachable or the config cannot be read, merged or written.
pub async fn run(command: SetupCommand) -> Result<(), String> {
    let lookup = |name: &str| std::env::var(name).ok();
    match command.action {
        SetupAction::Unsetup => {
            println!(
                "{}",
                unplan(command.harness, lookup)?.apply(command.dry_run)?
            );
            return Ok(());
        }
        SetupAction::Status => {
            println!("{}", status(command.harness, lookup)?);
            return Ok(());
        }
        SetupAction::Setup => {}
    }
    let outcome = prepare(command.harness, |name| std::env::var(name).ok()).await?;
    println!("{}", outcome.apply(command.dry_run)?);
    if command.harness == Harness::Freehand {
        println!("{}", FreehandSetup::notes());
    }
    if command.harness == Harness::Dsh {
        println!("{}", DshSetup::notes());
    }
    let notes = match command.harness {
        Harness::Droid => Some(FactorySetup::notes()),
        Harness::Kimi => Some(KimiSetup::notes()),
        Harness::Hermes => Some(HermesSetup::notes()),
        Harness::Mini => Some(MiniSetup::notes()),
        _ => None,
    };
    if let Some(notes) = notes {
        println!("{notes}");
    }
    if command.harness == Harness::Opencode {
        println!(
            "Restart the OpenCode service to load OPENCODE_MODELS_URL. No catalog startup plugin is needed."
        );
    }
    Ok(())
}

async fn prepare(
    harness: Harness,
    lookup: impl Fn(&str) -> Option<String>,
) -> Result<SetupOutcome, String> {
    let endpoint = HubEndpoint::from_lookup(&lookup);
    let client = HubClient::new(endpoint)?;
    client.check_reachable().await?;
    let endpoint = client.endpoint();
    match harness {
        Harness::Claude => {
            ClaudeSetup::plan(&lookup, endpoint, client.claude_settings().await.as_deref())
        }
        Harness::Codex => CodexSetup::plan(&lookup, endpoint),
        Harness::Opencode => {
            client
                .check_opencode_catalog(&OpencodeSetup::catalog_source(&lookup, endpoint)?)
                .await?;
            OpencodeSetup::plan(&lookup, endpoint)
        }
        Harness::CopilotCli => Ok(CopilotCliSetup::outcome(endpoint)),
        Harness::Pi => PiSetup::plan(&lookup, endpoint, &client.models().await),
        Harness::Aider => Ok(AgentSetup::aider(endpoint)),
        Harness::Goose => Ok(AgentSetup::goose(endpoint)),
        Harness::Cline => AgentSetup::cline(lookup, endpoint),
        Harness::Kilo => AgentSetup::kilo(lookup, endpoint),
        Harness::Freehand => FreehandSetup::plan(lookup, endpoint),
        Harness::Grok => GrokSetup::plan(lookup, endpoint),
        Harness::Dsh => DshSetup::plan(lookup, endpoint),
        Harness::Droid => FactorySetup::plan(lookup, endpoint),
        Harness::Qwen => QwenSetup::plan(lookup, endpoint),
        Harness::Kimi => KimiSetup::plan(lookup, endpoint),
        Harness::Crush => CrushSetup::plan(lookup, endpoint),
        Harness::Hermes => HermesSetup::plan(lookup, endpoint),
        Harness::Mini => MiniSetup::plan(lookup, endpoint),
    }
}

fn unsupported(harness: Harness, what: &str) -> String {
    format!(
        "{what} is not available for {} yet: it works for grok, dsh, droid, qwen, kimi, crush, hermes and mini",
        harness.command()
    )
}

/// What `llm-hub unsetup <harness>` removes: only the entry or block that setup wrote.
///
/// # Errors
/// Returns a message when the harness has no unsetup or its config cannot be read.
pub fn unplan(
    harness: Harness,
    lookup: impl Fn(&str) -> Option<String>,
) -> Result<SetupOutcome, String> {
    match harness {
        Harness::Grok => GrokSetup::unplan(lookup),
        Harness::Dsh => DshSetup::unplan(lookup),
        Harness::Droid => FactorySetup::unplan(lookup),
        Harness::Qwen => QwenSetup::unplan(lookup),
        Harness::Kimi => KimiSetup::unplan(lookup),
        Harness::Crush => CrushSetup::unplan(lookup),
        Harness::Hermes => HermesSetup::unplan(lookup),
        Harness::Mini => MiniSetup::unplan(lookup),
        other => Err(unsupported(other, "unsetup")),
    }
}

/// `configured: <path>` or `not configured: <path>` for `llm-hub setup status <harness>`.
///
/// # Errors
/// Returns a message when the harness has no status or its config cannot be read.
pub fn status(harness: Harness, lookup: impl Fn(&str) -> Option<String>) -> Result<String, String> {
    match harness {
        Harness::Grok => GrokSetup::status(lookup),
        Harness::Dsh => DshSetup::status(lookup),
        Harness::Droid => FactorySetup::status(lookup),
        Harness::Qwen => QwenSetup::status(lookup),
        Harness::Kimi => KimiSetup::status(lookup),
        Harness::Crush => CrushSetup::status(lookup),
        Harness::Hermes => HermesSetup::status(lookup),
        Harness::Mini => MiniSetup::status(lookup),
        other => Err(unsupported(other, "status")),
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    use super::*;

    fn parse(args: &[&str]) -> Result<Option<SetupCommand>, String> {
        SetupCommand::parse(&args.iter().map(ToString::to_string).collect::<Vec<_>>())
    }

    #[test]
    fn setup_names_a_harness_and_an_optional_dry_run() {
        assert_eq!(
            parse(&["setup", "opencode"]),
            Ok(Some(SetupCommand {
                harness: Harness::Opencode,
                dry_run: false,
                action: SetupAction::Setup
            }))
        );
        assert_eq!(
            parse(&["setup", "--dry-run", "copilot-cli"]),
            Ok(Some(SetupCommand {
                harness: Harness::CopilotCli,
                dry_run: true,
                action: SetupAction::Setup
            }))
        );
    }

    #[test]
    fn other_commands_are_not_setup() {
        assert_eq!(parse(&["claude"]), Ok(None));
        assert_eq!(parse(&[]), Ok(None));
    }

    #[test]
    fn a_missing_unknown_or_extra_argument_is_an_error() {
        assert!(parse(&["setup"]).unwrap_err().starts_with("usage:"));
        assert!(parse(&["setup", "--dry-run"]).is_err());
        assert!(
            parse(&["setup", "vim"])
                .unwrap_err()
                .contains("unknown agent `vim`")
        );
        assert!(
            parse(&["setup", "pi", "codex"])
                .unwrap_err()
                .contains("unexpected argument")
        );
    }

    async fn hub() -> MockServer {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/healthz"))
            .respond_with(ResponseTemplate::new(200))
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/v1/models"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({"data": [
                {"id": "copilot/m", "context_window": 128_000},
            ]})))
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/api/claude-code/settings"))
            .respond_with(ResponseTemplate::new(200).set_body_string(r#"{"model":"x"}"#))
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path(crate::services::opencode_catalog::CATALOG_PATH))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "llm-hub": {"models": {"copilot/m": {}}},
            })))
            .mount(&server)
            .await;
        server
    }

    fn lookup_of(vars: Vec<(&'static str, String)>) -> impl Fn(&str) -> Option<String> {
        move |name| {
            vars.iter()
                .find(|(key, _)| *key == name)
                .map(|(_, value)| value.clone())
        }
    }

    #[tokio::test]
    async fn an_unreachable_hub_stops_the_setup() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/healthz"))
            .respond_with(ResponseTemplate::new(503))
            .mount(&server)
            .await;

        let error = prepare(Harness::Pi, lookup_of(vec![("LLM_HUB_URL", server.uri())]))
            .await
            .unwrap_err();

        assert_eq!(
            error,
            format!("llm-hub is not reachable at {}", server.uri())
        );
    }

    #[tokio::test]
    async fn every_harness_gets_an_outcome_from_a_reachable_hub() {
        let server = hub().await;
        let home = tempfile::tempdir().unwrap();
        let vars = vec![
            ("LLM_HUB_URL", server.uri()),
            ("HOME", home.path().to_string_lossy().into_owned()),
        ];

        for harness in [
            Harness::Claude,
            Harness::Codex,
            Harness::Opencode,
            Harness::CopilotCli,
            Harness::Pi,
            Harness::Aider,
            Harness::Goose,
            Harness::Cline,
            Harness::Kilo,
            Harness::Freehand,
            Harness::Grok,
            Harness::Dsh,
            Harness::Droid,
            Harness::Qwen,
            Harness::Kimi,
            Harness::Crush,
            Harness::Hermes,
            Harness::Mini,
        ] {
            let outcome = prepare(harness, lookup_of(vars.clone())).await.unwrap();
            let message = outcome.apply(true).unwrap();
            assert!(!message.is_empty(), "{harness:?}");
        }
    }
    const REMOVABLE: [Harness; 8] = [
        Harness::Grok,
        Harness::Dsh,
        Harness::Droid,
        Harness::Qwen,
        Harness::Kimi,
        Harness::Crush,
        Harness::Hermes,
        Harness::Mini,
    ];

    fn home_lookup(home: &tempfile::TempDir) -> impl Fn(&str) -> Option<String> {
        lookup_of(vec![("HOME", home.path().to_string_lossy().into_owned())])
    }

    #[test]
    fn status_and_unsetup_work_for_every_harness_that_setup_writes() {
        let home = tempfile::tempdir().unwrap();
        for harness in REMOVABLE {
            let status = status(harness, home_lookup(&home)).unwrap();
            assert!(status.contains("configured"), "{harness:?}: {status}");
            let removal = unplan(harness, home_lookup(&home)).unwrap();
            assert!(removal.apply(true).is_ok(), "{harness:?}");
        }
    }

    #[test]
    fn status_and_unsetup_refuse_a_harness_without_them() {
        let home = tempfile::tempdir().unwrap();
        let status = status(Harness::Pi, home_lookup(&home)).unwrap_err();
        assert!(
            status.starts_with("status is not available for"),
            "{status}"
        );
        let removal = unplan(Harness::Claude, home_lookup(&home)).unwrap_err();
        assert!(
            removal.starts_with("unsetup is not available for"),
            "{removal}"
        );
    }

    #[test]
    fn unsetup_and_status_parse_with_their_flags() {
        assert_eq!(
            parse(&["unsetup", "--dry-run", "dsh"]),
            Ok(Some(SetupCommand {
                harness: Harness::Dsh,
                dry_run: true,
                action: SetupAction::Unsetup
            }))
        );
        assert_eq!(
            parse(&["setup", "status", "grok"]),
            Ok(Some(SetupCommand {
                harness: Harness::Grok,
                dry_run: false,
                action: SetupAction::Status
            }))
        );
    }
}
