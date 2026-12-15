/// A coding agent that `llm-hub <command>` starts against the hub.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Harness {
    Claude,
    Codex,
    Opencode,
    CopilotCli,
    Pi,
    Aider,
    Goose,
    Cline,
    Kilo,
    Freehand,
    Grok,
    Dsh,
    Droid,
    Qwen,
    Kimi,
    Crush,
    Hermes,
    Mini,
}

impl Harness {
    const ALL: [Self; 18] = [
        Self::Claude,
        Self::Codex,
        Self::Opencode,
        Self::CopilotCli,
        Self::Pi,
        Self::Aider,
        Self::Goose,
        Self::Cline,
        Self::Kilo,
        Self::Freehand,
        Self::Grok,
        Self::Dsh,
        Self::Droid,
        Self::Qwen,
        Self::Kimi,
        Self::Crush,
        Self::Hermes,
        Self::Mini,
    ];

    /// The harness that `llm-hub <command>` names, if any.
    #[must_use]
    pub fn from_command(command: &str) -> Option<Self> {
        Self::ALL
            .into_iter()
            .find(|harness| harness.command() == command)
    }

    /// The `llm-hub` subcommand name.
    #[must_use]
    pub fn command(self) -> &'static str {
        match self {
            Self::Claude => "claude",
            Self::Codex => "codex",
            Self::Opencode => "opencode",
            Self::CopilotCli => "copilot-cli",
            Self::Pi => "pi",
            Self::Aider => "aider",
            Self::Goose => "goose",
            Self::Cline => "cline",
            Self::Kilo => "kilo",
            Self::Freehand => "freehand",
            Self::Grok => "grok",
            Self::Dsh => "dsh",
            Self::Droid => "droid",
            Self::Qwen => "qwen",
            Self::Kimi => "kimi",
            Self::Crush => "crush",
            Self::Hermes => "hermes",
            Self::Mini => "mini",
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_command_name_round_trips() {
        for harness in Harness::ALL {
            assert_eq!(Harness::from_command(harness.command()), Some(harness));
        }
    }

    #[test]
    fn copilot_stays_free_for_login_and_logout() {
        assert_eq!(Harness::from_command("copilot"), None);
        assert_eq!(
            Harness::from_command("copilot-cli"),
            Some(Harness::CopilotCli)
        );
    }

    #[test]
    fn unknown_command_is_not_a_harness() {
        assert_eq!(Harness::from_command("service"), None);
        assert_eq!(Harness::from_command(""), None);
    }
}
