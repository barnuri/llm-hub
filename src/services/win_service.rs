//! The platform-independent half of the Windows service: argument parsing, the service plan and
//! command-line quoting. `win_scm` runs the plan against the Service Control Manager.

#![cfg_attr(
    not(windows),
    allow(dead_code, reason = "the Windows service is the only caller")
)]

use std::path::{Path, PathBuf};
use std::time::Duration;

use crate::consts::SERVICE_NAME;

/// Printed for `llm-hub service --help` and after a usage error.
pub const USAGE: &str = "usage: llm-hub service <action> [options]

actions:
  install     register and start the background service (reinstall-safe)
  handover    replace the running hub with this binary without dropping requests
  restart     restart the installed service
  uninstall   stop and remove the service
  status      show the service state

install options:
  --here      use the current directory as the service working directory
  --system    Windows: run as LocalSystem instead of the installing user
  --elevate   Windows: relaunch elevated (UAC) when not an administrator
  --dry-run   Windows: print what would happen and change nothing

restart and uninstall accept --elevate and --dry-run (Windows).
-h, --help prints this text and changes nothing.";

/// How long the service manager waits before each automatic restart after a crash.
pub const FAILURE_DELAYS: [Duration; 3] = [
    Duration::from_secs(10),
    Duration::from_secs(10),
    Duration::from_mins(1),
];
/// The failure count resets after this long without a failure.
pub const FAILURE_RESET: Duration = Duration::from_hours(1);
/// How long the supervisor waits before it starts the hub again.
pub const CHILD_RESTART_DELAY: Duration = Duration::from_secs(2);
/// Shown in the Services console.
pub const DESCRIPTION: &str = "llm-hub LLM proxy";

/// Flags of `service install`.
#[allow(
    clippy::struct_excessive_bools,
    reason = "One bool per command-line flag"
)]
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct InstallOptions {
    /// Use the current directory as the working directory.
    pub here: bool,
    /// Run as `LocalSystem` instead of the installing user.
    pub system: bool,
    /// Relaunch elevated when the caller is not an administrator.
    pub elevate: bool,
    /// Print the plan and change nothing.
    pub dry_run: bool,
}

/// Flags of `service restart` and `service uninstall`.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct AdminOptions {
    /// Relaunch elevated when the caller is not an administrator.
    pub elevate: bool,
    /// Print the plan and change nothing.
    pub dry_run: bool,
}

/// Arguments of the hidden `service run` entry that the SCM starts.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RunArgs {
    /// The hub's working directory.
    pub dir: PathBuf,
    /// The user profile to expose to the hub when the service runs as `LocalSystem`.
    pub profile: Option<PathBuf>,
}

/// A parsed `llm-hub service` command line.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Command {
    /// `service install`.
    Install(InstallOptions),
    /// `service handover`.
    Handover,
    /// `service restart`.
    Restart(AdminOptions),
    /// `service uninstall`.
    Uninstall(AdminOptions),
    /// `service status`.
    Status,
    /// `service run`, started by the SCM.
    Run(RunArgs),
}

/// The result of parsing: print the usage, or run a command.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Parsed {
    /// Print the usage and exit.
    Help,
    /// Run the command.
    Command(Command),
}

/// Parses the arguments after `service`. `windows` says whether the Windows-only flags apply.
///
/// # Errors
/// Fails on a missing or unknown action, an unknown flag or a flag for another OS.
pub fn parse(args: &[String], windows: bool) -> Result<Parsed, String> {
    if args.iter().any(|a| matches!(a.as_str(), "-h" | "--help")) {
        return Ok(Parsed::Help);
    }
    let Some((action, rest)) = args.split_first() else {
        return Err("missing action".to_string());
    };
    let command = match action.as_str() {
        "help" => return Ok(Parsed::Help),
        "install" => {
            let mut opts = InstallOptions::default();
            for flag in rest {
                match flag.as_str() {
                    "--here" => opts.here = true,
                    "--system" if windows => opts.system = true,
                    "--elevate" if windows => opts.elevate = true,
                    "--dry-run" if windows => opts.dry_run = true,
                    other => return Err(unknown_flag(other, action, windows)),
                }
            }
            Command::Install(opts)
        }
        "restart" | "uninstall" => {
            let mut opts = AdminOptions::default();
            for flag in rest {
                match flag.as_str() {
                    "--elevate" if windows => opts.elevate = true,
                    "--dry-run" if windows => opts.dry_run = true,
                    other => return Err(unknown_flag(other, action, windows)),
                }
            }
            if action == "restart" {
                Command::Restart(opts)
            } else {
                Command::Uninstall(opts)
            }
        }
        "handover" | "status" => {
            if let Some(extra) = rest.first() {
                return Err(unknown_flag(extra, action, windows));
            }
            if action == "handover" {
                Command::Handover
            } else {
                Command::Status
            }
        }
        "run" if windows => Command::Run(parse_run_args(rest)?),
        other => return Err(format!("unknown action {other}")),
    };
    Ok(Parsed::Command(command))
}

fn unknown_flag(flag: &str, action: &str, windows: bool) -> String {
    if matches!(flag, "--system" | "--elevate" | "--dry-run") && !windows {
        return format!("{flag} is only available on Windows");
    }
    format!("unknown option {flag} for service {action}")
}

fn parse_run_args(args: &[String]) -> Result<RunArgs, String> {
    let (mut dir, mut profile) = (None, None);
    let mut iter = args.iter();
    while let Some(flag) = iter.next() {
        let slot = match flag.as_str() {
            "--dir" => &mut dir,
            "--profile" => &mut profile,
            other => return Err(unknown_flag(other, "run", true)),
        };
        let value = iter.next().ok_or_else(|| format!("{flag} needs a value"))?;
        *slot = Some(PathBuf::from(value));
    }
    Ok(RunArgs {
        dir: dir.ok_or("run needs --dir")?,
        profile,
    })
}

/// Quotes one argument for a Windows command line (`CommandLineToArgvW` rules).
#[must_use]
pub fn quote_arg(arg: &str) -> String {
    if !arg.is_empty() && !arg.contains([' ', '\t', '"']) {
        return arg.to_string();
    }
    let mut out = String::from("\"");
    let mut backslashes = 0;
    for c in arg.chars() {
        match c {
            '\\' => backslashes += 1,
            '"' => {
                out.push_str(&"\\".repeat(backslashes * 2 + 1));
                out.push('"');
                backslashes = 0;
            }
            _ => {
                out.push_str(&"\\".repeat(backslashes));
                out.push(c);
                backslashes = 0;
            }
        }
    }
    out.push_str(&"\\".repeat(backslashes * 2));
    out.push('"');
    out
}

/// Joins `program` and `args` into one command line.
#[must_use]
pub fn command_line(program: &str, args: &[String]) -> String {
    std::iter::once(program)
        .chain(args.iter().map(String::as_str))
        .map(quote_arg)
        .collect::<Vec<_>>()
        .join(" ")
}

/// Splits a command line back into arguments, the inverse of `command_line`.
#[must_use]
pub fn split_command_line(line: &str) -> Vec<String> {
    let (mut args, mut current) = (Vec::new(), String::new());
    let (mut quoted, mut started) = (false, false);
    let mut chars = line.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '\\' => {
                let mut count = 1;
                while chars.peek() == Some(&'\\') {
                    chars.next();
                    count += 1;
                }
                started = true;
                if chars.peek() == Some(&'"') {
                    current.push_str(&"\\".repeat(count / 2));
                    if count % 2 == 1 {
                        chars.next();
                        current.push('"');
                    }
                } else {
                    current.push_str(&"\\".repeat(count));
                }
            }
            '"' => {
                quoted = !quoted;
                started = true;
            }
            c if c.is_whitespace() && !quoted => {
                if started {
                    args.push(std::mem::take(&mut current));
                    started = false;
                }
            }
            c => {
                current.push(c);
                started = true;
            }
        }
    }
    if started {
        args.push(current);
    }
    args
}

/// The arguments that follow the executable in the service's command line.
#[must_use]
pub fn launch_args(run: &RunArgs) -> Vec<String> {
    use super::service_manager::plain_windows_path;
    let mut args = vec![
        "service".to_string(),
        "run".to_string(),
        "--dir".to_string(),
        plain_windows_path(&run.dir),
    ];
    if let Some(profile) = &run.profile {
        args.push("--profile".to_string());
        args.push(plain_windows_path(profile));
    }
    args
}

/// Reads the working directory and profile back from an installed service's command line.
#[must_use]
pub fn run_args_from_command_line(line: &str) -> Option<RunArgs> {
    let args = split_command_line(line);
    let at = args.iter().position(|a| a == "run")?;
    parse_run_args(&args[at + 1..]).ok()
}

/// The account a service runs as: `None` for `LocalSystem`, otherwise `.\user` for a local
/// account and `DOMAIN\user` for a domain account.
#[must_use]
pub fn service_account(system: bool, user: &str, domain: &str, computer: &str) -> Option<String> {
    if system {
        return None;
    }
    if domain.is_empty() || domain.eq_ignore_ascii_case(computer) {
        return Some(format!(".\\{user}"));
    }
    Some(format!("{domain}\\{user}"))
}

/// The environment the supervisor gives the hub. A `LocalSystem` service passes the installing
/// user's profile so the hub finds that user's settings.
#[must_use]
pub fn child_env(profile: Option<&Path>) -> Vec<(String, String)> {
    use crate::consts::{SERVICE_BIND, SERVICE_PORT};
    let mut env = vec![
        ("LLM_HUB_SERVICE".to_string(), "1".to_string()),
        ("LLM_HUB_PORT".to_string(), SERVICE_PORT.to_string()),
        ("LLM_HUB_BIND".to_string(), SERVICE_BIND.to_string()),
    ];
    if let Some(profile) = profile {
        let home = super::service_manager::plain_windows_path(profile);
        env.push(("APPDATA".to_string(), format!("{home}\\AppData\\Roaming")));
        env.push((
            "LOCALAPPDATA".to_string(),
            format!("{home}\\AppData\\Local"),
        ));
        env.push(("USERPROFILE".to_string(), home.clone()));
        env.push(("HOME".to_string(), home));
    }
    env
}

/// Everything `service install` registers with the SCM, apart from the password.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ServicePlan {
    /// The service name.
    pub name: String,
    /// The hub binary, without a verbatim prefix.
    pub exe: String,
    /// The arguments after the binary.
    pub args: Vec<String>,
    /// `None` is `LocalSystem`.
    pub account: Option<String>,
}

impl ServicePlan {
    /// The full command line the SCM stores.
    #[must_use]
    pub fn command_line(&self) -> String {
        command_line(&self.exe, &self.args)
    }

    /// The text `--dry-run` prints.
    #[must_use]
    pub fn describe(&self) -> String {
        let account = self.account.as_deref().unwrap_or("LocalSystem");
        let delays: Vec<String> = FAILURE_DELAYS
            .iter()
            .map(|d| format!("{}s", d.as_secs()))
            .collect();
        format!(
            "service name: {}\ncommand line: {}\nstart type: automatic (delayed)\naccount: {account}\nfailure actions: restart after {} (reset after {}s)\ndescription: {DESCRIPTION}",
            self.name,
            self.command_line(),
            delays.join(", "),
            FAILURE_RESET.as_secs(),
        )
    }
}

/// Builds the plan for `exe` and the working directory `dir`.
#[must_use]
pub fn plan(
    exe: &Path,
    dir: &Path,
    account: Option<String>,
    profile: Option<PathBuf>,
) -> ServicePlan {
    let run = RunArgs {
        dir: dir.to_path_buf(),
        profile,
    };
    ServicePlan {
        name: SERVICE_NAME.to_string(),
        exe: super::service_manager::plain_windows_path(exe),
        args: launch_args(&run),
        account,
    }
}

/// What `service install` does about an existing registration.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InstallStep {
    /// No service exists: create it.
    Create,
    /// A service exists: stop it when it runs, rewrite its definition and start it again.
    Reconfigure {
        /// Whether the service runs now.
        stop_first: bool,
    },
}

/// Picks the step from the current state of the service.
#[must_use]
pub fn install_step(exists: bool, running: bool) -> InstallStep {
    if exists {
        InstallStep::Reconfigure {
            stop_first: running,
        }
    } else {
        InstallStep::Create
    }
}

/// The PowerShell command that runs this binary again elevated and waits for its exit code.
/// `args` are the original arguments without `--elevate`.
#[must_use]
pub fn elevate_command(exe: &str, args: &[String]) -> (String, Vec<String>) {
    let joined = args
        .iter()
        .map(|a| quote_arg(a))
        .collect::<Vec<_>>()
        .join(" ");
    let ps = |text: &str| text.replace('\'', "''");
    let script = format!(
        "$p = Start-Process -FilePath '{}' -ArgumentList '{}' -Verb RunAs -Wait -PassThru; exit $p.ExitCode",
        ps(exe),
        ps(&joined)
    );
    (
        "powershell".to_string(),
        vec!["-NoProfile".to_string(), "-Command".to_string(), script],
    )
}

/// The original arguments of this process with `--elevate` removed.
#[must_use]
pub fn without_elevate(args: &[String]) -> Vec<String> {
    args.iter().filter(|a| *a != "--elevate").cloned().collect()
}

/// A hub process the supervisor watches.
pub trait Supervised {
    /// Whether the process has exited.
    fn exited(&mut self) -> bool;
    /// Stops the process and waits for it.
    fn kill(&mut self);
}

/// Runs the hub until `stop` fires: starts it with `spawn`, restarts it `restart_delay` after it
/// exits and kills it when `stop` sends or closes.
pub fn supervise<C: Supervised>(
    mut spawn: impl FnMut() -> Result<C, String>,
    stop: &std::sync::mpsc::Receiver<()>,
    timing: (Duration, Duration),
    mut log: impl FnMut(&str),
) {
    use std::sync::mpsc::RecvTimeoutError::Timeout;
    let (poll, restart_delay) = timing;
    loop {
        match spawn() {
            Ok(mut child) => {
                log("hub started");
                loop {
                    if stop.recv_timeout(poll) != Err(Timeout) {
                        child.kill();
                        log("hub stopped");
                        return;
                    }
                    if child.exited() {
                        log("hub exited; restarting");
                        break;
                    }
                }
            }
            Err(error) => log(&format!("cannot start the hub: {error}")),
        }
        if stop.recv_timeout(restart_delay) != Err(Timeout) {
            return;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(list: &[&str]) -> Vec<String> {
        list.iter().map(ToString::to_string).collect()
    }

    fn cmd(list: &[&str], windows: bool) -> Result<Parsed, String> {
        parse(&args(list), windows)
    }

    #[test]
    fn help_prints_usage_for_every_spelling_and_position() {
        for list in [
            &["--help"][..],
            &["-h"],
            &["help"],
            &["install", "--help"],
            &["uninstall", "-h"],
            &["install", "--system", "--help"],
        ] {
            assert_eq!(cmd(list, true), Ok(Parsed::Help), "{list:?}");
        }
    }

    #[test]
    fn a_missing_or_unknown_action_is_an_error() {
        assert_eq!(cmd(&[], true), Err("missing action".to_string()));
        assert_eq!(
            cmd(&["frobnicate"], true),
            Err("unknown action frobnicate".to_string())
        );
    }

    #[test]
    fn unknown_flags_are_errors_not_actions() {
        assert_eq!(
            cmd(&["install", "--bogus"], true),
            Err("unknown option --bogus for service install".to_string())
        );
        assert!(cmd(&["status", "--here"], true).is_err());
        assert!(cmd(&["handover", "x"], true).is_err());
        assert!(cmd(&["restart", "--system"], true).is_err());
    }

    #[test]
    fn install_flags_are_parsed() {
        assert_eq!(
            cmd(&["install"], true),
            Ok(Parsed::Command(Command::Install(InstallOptions::default())))
        );
        let all = InstallOptions {
            here: true,
            system: true,
            elevate: true,
            dry_run: true,
        };
        assert_eq!(
            cmd(
                &["install", "--here", "--system", "--elevate", "--dry-run"],
                true
            ),
            Ok(Parsed::Command(Command::Install(all)))
        );
    }

    #[test]
    fn windows_only_flags_are_rejected_elsewhere() {
        assert_eq!(
            cmd(&["install", "--system"], false),
            Err("--system is only available on Windows".to_string())
        );
        assert!(cmd(&["uninstall", "--elevate"], false).is_err());
        assert!(cmd(&["run", "--dir", "x"], false).is_err());
        assert!(cmd(&["install", "--here"], false).is_ok());
    }

    #[test]
    fn simple_actions_are_parsed() {
        let admin = AdminOptions {
            elevate: true,
            dry_run: true,
        };
        assert_eq!(
            cmd(&["restart", "--elevate", "--dry-run"], true),
            Ok(Parsed::Command(Command::Restart(admin)))
        );
        assert_eq!(
            cmd(&["uninstall", "--dry-run"], true),
            Ok(Parsed::Command(Command::Uninstall(AdminOptions {
                elevate: false,
                dry_run: true
            })))
        );
        assert_eq!(cmd(&["status"], true), Ok(Parsed::Command(Command::Status)));
        assert_eq!(
            cmd(&["handover"], true),
            Ok(Parsed::Command(Command::Handover))
        );
    }

    #[test]
    fn run_args_need_a_dir_and_values() {
        assert_eq!(
            cmd(
                &["run", "--dir", r"C:\a b", "--profile", r"C:\Users\me"],
                true
            ),
            Ok(Parsed::Command(Command::Run(RunArgs {
                dir: PathBuf::from(r"C:\a b"),
                profile: Some(PathBuf::from(r"C:\Users\me")),
            })))
        );
        assert_eq!(cmd(&["run"], true), Err("run needs --dir".to_string()));
        assert_eq!(
            cmd(&["run", "--dir"], true),
            Err("--dir needs a value".to_string())
        );
        assert!(cmd(&["run", "--x"], true).is_err());
    }

    #[test]
    fn quoting_follows_the_windows_rules() {
        assert_eq!(quote_arg("plain"), "plain");
        assert_eq!(quote_arg(""), "\"\"");
        assert_eq!(quote_arg(r"C:\Program Files\x"), r#""C:\Program Files\x""#);
        assert_eq!(quote_arg(r"C:\dir with space\"), r#""C:\dir with space\\""#);
        assert_eq!(quote_arg(r#"a"b"#), r#""a\"b""#);
        assert_eq!(quote_arg(r#"a\"b c"#), r#""a\\\"b c""#);
    }

    #[test]
    fn splitting_inverts_quoting() {
        for original in [
            args(&["C:\\Program Files\\llm-hub.exe", "service", "run"]),
            args(&["a b", "", "c\\", "d\"e", "f\\\\g h\\"]),
        ] {
            let line = command_line(&original[0], &original[1..]);
            assert_eq!(split_command_line(&line), original, "{line}");
        }
        assert_eq!(split_command_line("  a   b  "), args(&["a", "b"]));
        assert_eq!(split_command_line(""), Vec::<String>::new());
    }

    #[test]
    fn the_plan_has_the_exact_command_line() {
        let plan = plan(
            Path::new(r"\\?\C:\Users\Me User\llm-hub\llm-hub.exe"),
            Path::new(r"C:\Users\Me User\llm-hub"),
            Some(r".\Me User".to_string()),
            None,
        );

        assert_eq!(
            plan.command_line(),
            r#""C:\Users\Me User\llm-hub\llm-hub.exe" service run --dir "C:\Users\Me User\llm-hub""#
        );
        assert_eq!(plan.name, "llm-hub");
        let text = plan.describe();
        assert!(text.contains("account: .\\Me User"));
        assert!(text.contains("restart after 10s, 10s, 60s (reset after 3600s)"));
        assert!(text.contains("delayed"));
    }

    #[test]
    fn a_system_plan_names_localsystem_and_the_profile() {
        let plan = plan(
            Path::new(r"C:\h\llm-hub.exe"),
            Path::new(r"C:\Users\me\llm-hub"),
            None,
            Some(PathBuf::from(r"C:\Users\me")),
        );

        assert!(plan.describe().contains("account: LocalSystem"));
        let parsed = run_args_from_command_line(&plan.command_line());
        assert_eq!(
            parsed,
            Some(RunArgs {
                dir: PathBuf::from(r"C:\Users\me\llm-hub"),
                profile: Some(PathBuf::from(r"C:\Users\me")),
            })
        );
        assert_eq!(run_args_from_command_line("llm-hub.exe"), None);
    }

    #[test]
    fn accounts_are_local_or_domain_qualified() {
        assert_eq!(service_account(true, "me", "PC", "PC"), None);
        assert_eq!(
            service_account(false, "me", "pc", "PC"),
            Some(r".\me".to_string())
        );
        assert_eq!(
            service_account(false, "me", "", "PC"),
            Some(r".\me".to_string())
        );
        assert_eq!(
            service_account(false, "me", "CORP", "PC"),
            Some(r"CORP\me".to_string())
        );
    }

    #[test]
    fn the_child_env_keeps_the_service_settings() {
        let env = child_env(None);
        assert_eq!(
            env,
            vec![
                ("LLM_HUB_SERVICE".to_string(), "1".to_string()),
                ("LLM_HUB_PORT".to_string(), "8888".to_string()),
                ("LLM_HUB_BIND".to_string(), "0.0.0.0".to_string()),
            ]
        );
        let env = child_env(Some(Path::new(r"C:\Users\me")));
        assert!(env.contains(&("USERPROFILE".to_string(), r"C:\Users\me".to_string())));
        assert!(env.contains(&("HOME".to_string(), r"C:\Users\me".to_string())));
        assert!(env.contains(&(
            "APPDATA".to_string(),
            r"C:\Users\me\AppData\Roaming".to_string()
        )));
        assert!(env.contains(&(
            "LOCALAPPDATA".to_string(),
            r"C:\Users\me\AppData\Local".to_string()
        )));
    }

    #[test]
    fn install_is_idempotent_over_every_state() {
        assert_eq!(install_step(false, false), InstallStep::Create);
        assert_eq!(
            install_step(true, false),
            InstallStep::Reconfigure { stop_first: false }
        );
        assert_eq!(
            install_step(true, true),
            InstallStep::Reconfigure { stop_first: true }
        );
    }

    #[test]
    fn elevation_relaunches_without_the_flag_and_escapes_quotes() {
        let original = args(&["service", "install", "--elevate", "--here"]);
        let kept = without_elevate(&original);
        assert_eq!(kept, args(&["service", "install", "--here"]));

        let (program, ps_args) = elevate_command(r"C:\it's\llm-hub.exe", &kept);

        assert_eq!(program, "powershell");
        assert_eq!(ps_args[0], "-NoProfile");
        assert_eq!(
            ps_args[2],
            r"$p = Start-Process -FilePath 'C:\it''s\llm-hub.exe' -ArgumentList 'service install --here' -Verb RunAs -Wait -PassThru; exit $p.ExitCode"
        );
    }

    #[test]
    fn the_failure_policy_is_three_restarts_with_an_hour_reset() {
        assert_eq!(FAILURE_DELAYS.map(|d| d.as_secs()), [10, 10, 60]);
        assert_eq!(FAILURE_RESET, Duration::from_hours(1));
        assert_eq!(CHILD_RESTART_DELAY, Duration::from_secs(2));
    }

    struct FakeChild {
        polls_left: u32,
        killed: std::sync::Arc<std::sync::atomic::AtomicU32>,
    }

    impl Supervised for FakeChild {
        fn exited(&mut self) -> bool {
            self.polls_left = self.polls_left.saturating_sub(1);
            self.polls_left == 0
        }

        fn kill(&mut self) {
            self.killed
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        }
    }

    const FAST: (Duration, Duration) = (Duration::from_millis(1), Duration::from_millis(1));

    #[test]
    fn a_stop_kills_the_running_hub_and_ends_supervision() {
        let (tx, rx) = std::sync::mpsc::channel();
        let killed = std::sync::Arc::new(std::sync::atomic::AtomicU32::new(0));
        let mut log = Vec::new();
        tx.send(()).unwrap();

        supervise(
            || {
                Ok(FakeChild {
                    polls_left: u32::MAX,
                    killed: std::sync::Arc::clone(&killed),
                })
            },
            &rx,
            FAST,
            |line| log.push(line.to_string()),
        );

        assert_eq!(killed.load(std::sync::atomic::Ordering::SeqCst), 1);
        assert_eq!(log, ["hub started", "hub stopped"]);
    }

    #[test]
    fn an_exited_hub_is_started_again_and_a_failed_start_is_retried() {
        let (tx, rx) = std::sync::mpsc::channel();
        let killed = std::sync::Arc::new(std::sync::atomic::AtomicU32::new(0));
        let mut starts = 0;
        let mut log = Vec::new();

        supervise(
            || {
                starts += 1;
                match starts {
                    1 => Err("no exe".to_string()),
                    2 => Ok(FakeChild {
                        polls_left: 1,
                        killed: std::sync::Arc::clone(&killed),
                    }),
                    _ => {
                        tx.send(()).unwrap();
                        Ok(FakeChild {
                            polls_left: u32::MAX,
                            killed: std::sync::Arc::clone(&killed),
                        })
                    }
                }
            },
            &rx,
            FAST,
            |line| log.push(line.to_string()),
        );

        assert_eq!(
            log,
            [
                "cannot start the hub: no exe",
                "hub started",
                "hub exited; restarting",
                "hub started",
                "hub stopped"
            ]
        );
        assert_eq!(killed.load(std::sync::atomic::Ordering::SeqCst), 1);
    }

    #[test]
    fn a_stop_during_the_restart_delay_ends_supervision() {
        let (tx, rx) = std::sync::mpsc::channel();
        drop(tx);

        supervise(|| Err::<FakeChild, _>("x".to_string()), &rx, FAST, |_| ());
    }
}
