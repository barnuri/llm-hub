use std::collections::BTreeMap;
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde_json::json;
use tokio::io::AsyncReadExt;
use tokio::process::{Child, Command};

use super::{BenchRecord, BenchStatus, BenchSuite, limits::Limits};
use crate::configs::OpencodeContextCaps;
use crate::schemas::launch::hub_model::HubModel;
use crate::schemas::launch::launch_args::LaunchArgs;
use crate::schemas::launch::profile_filter::ProfileFilter;
use crate::schemas::launch::smart_auto_flags::SmartAutoFlags;
use crate::services::launch::claude_launcher::ClaudeLauncher;
use crate::services::launch::codex_launcher::CodexLauncher;
use crate::services::launch::copilot_cli_launcher::CopilotCliLauncher;
use crate::services::launch::dsh_launcher::DshLauncher;
use crate::services::launch::freehand_launcher::FreehandLauncher;
use crate::services::launch::grok_launcher::GrokLauncher;
use crate::services::launch::harness::Harness;
use crate::services::launch::hub_endpoint::HubEndpoint;
use crate::services::launch::openai_launcher::OpenAiLauncher;
use crate::services::launch::opencode_harness_launcher::OpencodeHarnessLauncher;
use crate::services::launch::opencode_launcher::OpencodeLauncher;
use crate::services::launch::pi_launcher::PiLauncher;

static NEXT_WORKSPACE: AtomicU64 = AtomicU64::new(0);

const OUTPUT_LIMIT: usize = 16_384;

const HARNESS_TASK: HarnessTask = HarnessTask {
    id: "csv-total",
    prompt: "Fix src/main.rs so the program reads integers from input.csv and prints their sum. Keep every protected file unchanged. Run only commands needed to inspect, edit, and verify the repository.",
    files: &[
        (
            "Cargo.toml",
            include_str!("harness_tasks/csv-total/Cargo.toml"),
        ),
        (
            "src/main.rs",
            include_str!("harness_tasks/csv-total/src/main.rs"),
        ),
        (
            "input.csv",
            include_str!("harness_tasks/csv-total/input.csv"),
        ),
    ],
    protected: &["Cargo.toml", "input.csv"],
};

#[derive(Clone, Copy, Debug)]
struct HarnessTask {
    id: &'static str,
    prompt: &'static str,
    files: &'static [(&'static str, &'static str)],
    protected: &'static [&'static str],
}

#[derive(Debug, PartialEq, Eq)]
struct HarnessSpec {
    program: String,
    args: Vec<String>,
    env: Vec<(String, String)>,
}

#[derive(Debug)]
struct HarnessOutcome {
    status: BenchStatus,
    detail: String,
    exit_code: Option<i32>,
    timeout: bool,
}

#[derive(Debug)]
struct Workspace(PathBuf);

impl Workspace {
    fn new() -> std::io::Result<Self> {
        let unique = NEXT_WORKSPACE.fetch_add(1, Ordering::Relaxed);
        let path =
            std::env::temp_dir().join(format!("llm-hub-bench-{}-{unique}", std::process::id()));
        std::fs::create_dir(&path)?;
        Ok(Self(path))
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for Workspace {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

pub fn run(model: &str) -> BenchRecord {
    BenchRecord {
        schema: 1,
        model: model.to_owned(),
        suite: BenchSuite::Harness,
        case: "harness".to_owned(),
        status: BenchStatus::Skipped,
        metrics: json!({}),
        started_at: String::new(),
        wall_s: 0.0,
        detail: "suite wiring is not implemented".to_owned(),
    }
}

pub(crate) async fn run_harness(model: &str, harness: Harness, limits: Limits) -> BenchRecord {
    let limits = Limits::clamp(limits);
    let started = Instant::now();
    let started_at = timestamp();
    let workspace = match Workspace::new() {
        Ok(workspace) => workspace,
        Err(error) => {
            return error_record(
                model,
                HARNESS_TASK.id,
                &started_at,
                started.elapsed(),
                format!("cannot create task directory: {error}"),
            );
        }
    };
    let baseline = match materialize_task(&HARNESS_TASK, workspace.path()) {
        Ok(baseline) => baseline,
        Err(error) => {
            return error_record(
                model,
                HARNESS_TASK.id,
                &started_at,
                started.elapsed(),
                error,
            );
        }
    };
    let home = workspace.path().join("home");
    if let Err(error) = std::fs::create_dir_all(&home) {
        return error_record(
            model,
            HARNESS_TASK.id,
            &started_at,
            started.elapsed(),
            format!("cannot create isolated home: {error}"),
        );
    }
    let endpoint = HubEndpoint::from_lookup(|name| std::env::var(name).ok());
    let spec = match build_spec(harness, &endpoint, model, HARNESS_TASK.prompt, &home) {
        Ok(spec) => spec,
        Err(error) => {
            return error_record(
                model,
                HARNESS_TASK.id,
                &started_at,
                started.elapsed(),
                error,
            );
        }
    };
    let outcome = execute(spec, workspace.path(), &home, limits.harness_timeout).await;
    let protected_changed = protected_changes(&baseline, workspace.path(), HARNESS_TASK.protected);
    let status = classify_result(outcome.status, &protected_changed, workspace.path());
    let detail = result_detail(&outcome, &protected_changed);
    BenchRecord {
        schema: 1,
        model: model.to_owned(),
        suite: BenchSuite::Harness,
        case: format!("{}:{}", harness.command(), HARNESS_TASK.id),
        status,
        metrics: json!({
            "exit_code": outcome.exit_code,
            "timeout": outcome.timeout,
            "protected_changes": protected_changed,
        }),
        started_at,
        wall_s: started.elapsed().as_secs_f64(),
        detail,
    }
}

#[allow(clippy::too_many_lines, reason = "one match arm per harness")]
fn build_spec(
    harness: Harness,
    endpoint: &HubEndpoint,
    model: &str,
    prompt: &str,
    home: &Path,
) -> Result<HarnessSpec, String> {
    let args = match harness {
        Harness::Droid
        | Harness::Qwen
        | Harness::Kimi
        | Harness::Crush
        | Harness::Hermes
        | Harness::Mini => {
            return Err(format!(
                "the benchmark has no headless recipe for {} yet",
                harness.command()
            ));
        }
        Harness::Claude => LaunchArgs::parse(vec![
            model.to_owned(),
            "-p".to_owned(),
            prompt.to_owned(),
            "--dangerously-skip-permissions".to_owned(),
        ]),
        Harness::Codex => LaunchArgs::parse(vec![
            model.to_owned(),
            "exec".to_owned(),
            "--sandbox".to_owned(),
            "workspace-write".to_owned(),
            "--skip-git-repo-check".to_owned(),
            prompt.to_owned(),
        ]),
        Harness::Opencode => {
            LaunchArgs::parse(vec![model.to_owned(), "run".to_owned(), prompt.to_owned()])
        }
        Harness::CopilotCli => LaunchArgs::parse(vec![
            model.to_owned(),
            "-p".to_owned(),
            prompt.to_owned(),
            "--yolo".to_owned(),
        ]),
        Harness::Pi => LaunchArgs::parse(vec![
            model.to_owned(),
            "--print".to_owned(),
            prompt.to_owned(),
        ]),
        Harness::Aider => LaunchArgs::parse(vec![
            model.to_owned(),
            "--yes-always".to_owned(),
            prompt.to_owned(),
        ]),
        Harness::Goose => LaunchArgs::parse(vec![
            model.to_owned(),
            "run".to_owned(),
            prompt.to_owned(),
            "--interactive=false".to_owned(),
        ]),
        Harness::Cline => LaunchArgs::parse(vec![
            model.to_owned(),
            "--json".to_owned(),
            "--auto-approve".to_owned(),
            "true".to_owned(),
            prompt.to_owned(),
        ]),
        Harness::Kilo => LaunchArgs::parse(vec![
            model.to_owned(),
            "run".to_owned(),
            "--auto".to_owned(),
            prompt.to_owned(),
        ]),
        Harness::Freehand | Harness::Grok => {
            LaunchArgs::parse(vec![model.to_owned(), "-p".to_owned(), prompt.to_owned()])
        }
        Harness::Dsh => LaunchArgs::parse(vec![
            "--profile".to_owned(),
            "headless".to_owned(),
            "--json".to_owned(),
            prompt.to_owned(),
        ]),
    };
    let profiles = ProfileFilter::default();
    let smart_auto = SmartAutoFlags::default();
    let catalog = HubModel::list_from(&json!({"data": [{"id": model}]}));
    let launch = match harness {
        Harness::Claude => ClaudeLauncher::spec(endpoint, args, None, &profiles, &smart_auto, None),
        Harness::Codex => CodexLauncher::spec(endpoint, args, &catalog),
        Harness::Opencode => OpencodeLauncher::spec(
            endpoint,
            args,
            &catalog,
            &profiles,
            &smart_auto,
            &OpencodeContextCaps::default(),
        ),
        Harness::CopilotCli => CopilotCliLauncher::spec(endpoint, args, &catalog),
        Harness::Pi => {
            let extension = home.join("pi-extension.ts");
            std::fs::write(&extension, include_str!("../launch/pi_extension.ts"))
                .map_err(|error| format!("cannot write pi extension: {error}"))?;
            PiLauncher::spec(endpoint, args, &extension, &profiles)
        }
        Harness::Aider => OpenAiLauncher::aider(endpoint, args),
        Harness::Goose => OpenAiLauncher::goose(endpoint, args),
        Harness::Cline => OpencodeHarnessLauncher::cline(endpoint, args),
        Harness::Kilo => OpencodeHarnessLauncher::spec(endpoint, args),
        Harness::Freehand => FreehandLauncher::spec(endpoint, args),
        Harness::Grok => GrokLauncher::spec(endpoint, args),
        Harness::Dsh => DshLauncher::spec(endpoint, args),
        Harness::Droid
        | Harness::Qwen
        | Harness::Kimi
        | Harness::Crush
        | Harness::Hermes
        | Harness::Mini => {
            return Err("no headless recipe".to_owned());
        }
    };
    let (program, args, env) = launch.command_parts();
    let mut env = env.to_vec();
    if !env
        .iter()
        .any(|(name, _)| name == HubEndpoint::api_key_var())
    {
        env.push((
            HubEndpoint::api_key_var().to_owned(),
            endpoint.api_key().to_owned(),
        ));
    }
    Ok(HarnessSpec {
        program: program.to_string_lossy().into_owned(),
        args: args.to_vec(),
        env,
    })
}

async fn execute(spec: HarnessSpec, cwd: &Path, home: &Path, timeout: Duration) -> HarnessOutcome {
    let mut command = Command::new(&spec.program);
    command
        .args(&spec.args)
        .env_clear()
        .envs(spec.env)
        .env("PATH", inherited_path())
        .env("HOME", home)
        .env("XDG_CONFIG_HOME", home.join(".config"))
        .env("XDG_CACHE_HOME", home.join(".cache"));
    for (name, default_dir) in [("RUSTUP_HOME", ".rustup"), ("CARGO_HOME", ".cargo")] {
        if let Some(value) = inherited_home_env(
            std::env::var_os(name),
            std::env::var_os("HOME"),
            default_dir,
        ) {
            command.env(name, value);
        }
    }
    command
        .current_dir(cwd)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    #[cfg(unix)]
    command.process_group(0);

    let mut child = match command.spawn() {
        Ok(child) => child,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return HarnessOutcome {
                status: BenchStatus::Skipped,
                detail: format!("harness is not installed: {}", spec.program),
                exit_code: None,
                timeout: false,
            };
        }
        Err(error) => {
            return HarnessOutcome {
                status: BenchStatus::Error,
                detail: format!("cannot start harness: {error}"),
                exit_code: None,
                timeout: false,
            };
        }
    };
    match tokio::time::timeout(timeout, drive_child(&mut child)).await {
        Ok(Ok((status, output))) if status.success() => HarnessOutcome {
            status: BenchStatus::Pass,
            detail: output,
            exit_code: status.code(),
            timeout: false,
        },
        Ok(Ok((status, output))) => HarnessOutcome {
            status: BenchStatus::Fail,
            detail: format!("harness exited with {status}: {output}"),
            exit_code: status.code(),
            timeout: false,
        },
        Ok(Err(error)) => HarnessOutcome {
            status: BenchStatus::Error,
            detail: format!("cannot await harness: {error}"),
            exit_code: None,
            timeout: false,
        },
        Err(_) => {
            #[cfg(unix)]
            let pid = child.id();
            let _ = child.kill().await;
            #[cfg(unix)]
            if let Some(pid) = pid {
                crate::services::managed_process::kill_process_group(pid);
            }
            HarnessOutcome {
                status: BenchStatus::Timeout,
                detail: format!("harness exceeded {} seconds", timeout.as_secs()),
                exit_code: None,
                timeout: true,
            }
        }
    }
}

fn inherited_path() -> OsString {
    std::env::var_os("PATH").unwrap_or_default()
}

fn inherited_home_env(
    explicit: Option<OsString>,
    home: Option<OsString>,
    default_dir: &str,
) -> Option<OsString> {
    if explicit.is_some() {
        return explicit;
    }
    let path = Path::new(&home?).join(default_dir);
    path.exists().then(|| path.into_os_string())
}

async fn drive_child(child: &mut Child) -> std::io::Result<(std::process::ExitStatus, String)> {
    let stdout = child.stdout.take();
    let stderr = child.stderr.take();
    let (status, stdout, stderr) = tokio::join!(child.wait(), read_pipe(stdout), read_pipe(stderr));
    let mut bytes = stdout?;
    bytes.extend_from_slice(&stderr?);
    Ok((status?, output_tail(&bytes)))
}

async fn read_pipe(pipe: Option<impl tokio::io::AsyncRead + Unpin>) -> std::io::Result<Vec<u8>> {
    let Some(pipe) = pipe else {
        return Ok(Vec::new());
    };
    let mut bytes = Vec::with_capacity(OUTPUT_LIMIT);
    pipe.take(u64::try_from(OUTPUT_LIMIT).unwrap_or(u64::MAX))
        .read_to_end(&mut bytes)
        .await?;
    Ok(bytes)
}

fn output_tail(bytes: &[u8]) -> String {
    let text = String::from_utf8_lossy(bytes);
    let skip = text.chars().count().saturating_sub(2_000);
    text.chars().skip(skip).collect()
}

fn materialize_task(task: &HarnessTask, root: &Path) -> Result<BTreeMap<String, String>, String> {
    let mut baseline = BTreeMap::new();
    for (name, contents) in task.files {
        let path = root.join(name);
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)
                .map_err(|error| format!("cannot create {}: {error}", parent.display()))?;
        }
        std::fs::write(&path, contents)
            .map_err(|error| format!("cannot write {}: {error}", path.display()))?;
        baseline.insert((*name).to_owned(), (*contents).to_owned());
    }
    Ok(baseline)
}

fn protected_changes(
    baseline: &BTreeMap<String, String>,
    root: &Path,
    protected: &[&str],
) -> Vec<String> {
    protected
        .iter()
        .filter_map(|name| {
            let current = std::fs::read_to_string(root.join(name)).ok();
            (current.as_deref() != baseline.get(*name).map(String::as_str))
                .then(|| (*name).to_owned())
        })
        .collect()
}

fn classify_result(
    process_status: BenchStatus,
    protected_changed: &[String],
    root: &Path,
) -> BenchStatus {
    if process_status != BenchStatus::Pass {
        return process_status;
    }
    if !protected_changed.is_empty() {
        return BenchStatus::Fail;
    }
    grade_csv_task(root)
}

fn grade_csv_task(root: &Path) -> BenchStatus {
    grade_csv_task_detailed(root).0
}

/// Env vars of the parent build or coverage run that must not reach the nested cargo.
const INHERITED_BUILD_ENV: [&str; 6] = [
    "CARGO_TARGET_DIR",
    "RUSTC_WRAPPER",
    "RUSTC_WORKSPACE_WRAPPER",
    "LLVM_PROFILE_FILE",
    "CARGO_BUILD_TARGET_DIR",
    "RUSTFLAGS",
];

/// Grades the task and, on a fail, returns a short reason without any file content or secrets.
fn grade_csv_task_detailed(root: &Path) -> (BenchStatus, Option<String>) {
    let mut command = std::process::Command::new("cargo");
    command
        .args(["run", "--quiet"])
        .current_dir(root)
        .env("CARGO_HOME", root.join("cargo-home"))
        .env("CARGO_TARGET_DIR", root.join("target"))
        .env("CARGO_NET_OFFLINE", "true");
    for (name, _) in std::env::vars_os().filter_map(|(n, v)| Some((n.into_string().ok()?, v))) {
        if name.starts_with("CARGO_LLVM_COV") || INHERITED_BUILD_ENV[2..].contains(&name.as_str()) {
            command.env_remove(name);
        }
    }
    command.env_remove("RUSTC_WRAPPER");
    let output = match command.output() {
        Ok(output) => output,
        Err(err) => {
            return (
                BenchStatus::Fail,
                Some(format!("cargo did not start: {:?}", err.kind())),
            );
        }
    };
    if output.status.success() && output.stdout == b"24\n" {
        return (BenchStatus::Pass, None);
    }
    let reason = if output.status.success() {
        "cargo run succeeded but stdout was not the expected answer".to_string()
    } else {
        format!("cargo run exited {:?}", output.status.code())
    };
    (BenchStatus::Fail, Some(reason))
}

fn result_detail(outcome: &HarnessOutcome, protected_changed: &[String]) -> String {
    if protected_changed.is_empty() {
        return outcome.detail.clone();
    }
    format!("protected files changed: {}", protected_changed.join(", "))
}

fn timestamp() -> String {
    let seconds = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs();
    let days = i64::try_from(seconds / 86_400).unwrap_or_default();
    let seconds_of_day = seconds % 86_400;
    let hour = seconds_of_day / 3_600;
    let minute = seconds_of_day / 60 % 60;
    let second = seconds_of_day % 60;
    let (year, month, day) = civil_date(days);
    format!("{year:04}-{month:02}-{day:02}T{hour:02}:{minute:02}:{second:02}Z")
}

fn civil_date(days_since_epoch: i64) -> (i64, u32, u32) {
    let adjusted = days_since_epoch + 719_468;
    let era = if adjusted >= 0 {
        adjusted
    } else {
        adjusted - 146_096
    } / 146_097;
    let day_of_era = adjusted - era * 146_097;
    let year_of_era =
        (day_of_era - day_of_era / 1_460 + day_of_era / 36_524 - day_of_era / 146_096) / 365;
    let mut year = year_of_era + era * 400;
    let day_of_year = day_of_era - (365 * year_of_era + year_of_era / 4 - year_of_era / 100);
    let month_prime = (5 * day_of_year + 2) / 153;
    let day = day_of_year - (153 * month_prime + 2) / 5 + 1;
    let month = if month_prime < 10 {
        month_prime + 3
    } else {
        month_prime - 9
    };
    if month <= 2 {
        year += 1;
    }
    (
        year,
        u32::try_from(month).unwrap_or(1),
        u32::try_from(day).unwrap_or(1),
    )
}

fn error_record(
    model: &str,
    case: &str,
    started_at: &str,
    elapsed: Duration,
    detail: String,
) -> BenchRecord {
    BenchRecord {
        schema: 1,
        model: model.to_owned(),
        suite: BenchSuite::Harness,
        case: case.to_owned(),
        status: BenchStatus::Error,
        metrics: json!({}),
        started_at: started_at.to_owned(),
        wall_s: elapsed.as_secs_f64(),
        detail,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_harness_builds_a_non_interactive_model_command() {
        let endpoint = HubEndpoint::from_lookup(|_| None);
        let home = tempfile::tempdir().unwrap();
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
        ] {
            let spec = build_spec(harness, &endpoint, "local/m", "fix it", home.path()).unwrap();
            assert_eq!(
                spec.program,
                match harness {
                    Harness::Claude => "claude",
                    Harness::Codex => "codex",
                    Harness::Opencode => "opencode",
                    Harness::CopilotCli => "copilot",
                    Harness::Pi => "pi",
                    Harness::Aider => "aider",
                    Harness::Goose => "goose",
                    Harness::Cline => "cline",
                    Harness::Kilo => "kilo",
                    Harness::Freehand => "freehand",
                    Harness::Grok => "grok",
                    Harness::Dsh => "dsh",
                    _ => unreachable!("not in the list above"),
                }
            );
            assert!(spec.args.iter().any(|arg| arg.contains("fix it")));
            let non_interactive = match harness {
                Harness::Claude => vec!["--dangerously-skip-permissions"],
                Harness::Codex => vec!["--sandbox", "workspace-write", "--skip-git-repo-check"],
                Harness::Opencode => vec!["run"],
                Harness::CopilotCli => vec!["--yolo"],
                Harness::Pi => vec!["--print"],
                Harness::Aider => vec!["--yes-always"],
                Harness::Goose => vec!["--interactive=false"],
                Harness::Cline => vec!["--auto-approve", "true"],
                Harness::Kilo => vec!["--auto"],
                Harness::Freehand | Harness::Grok => vec!["-p"],
                Harness::Dsh => vec!["--json"],
                _ => unreachable!("not in the list above"),
            };
            assert!(
                spec.args
                    .windows(non_interactive.len())
                    .any(|args| args == non_interactive)
            );
            assert!(spec.env.iter().any(|(name, value)| {
                name == HubEndpoint::api_key_var() && value == endpoint.api_key()
            }));
        }
    }

    #[test]
    fn materialize_and_grade_accept_the_fixed_task() {
        let dir = tempfile::tempdir().unwrap();
        let baseline = materialize_task(&HARNESS_TASK, dir.path()).unwrap();
        std::fs::write(
            dir.path().join("src/main.rs"),
            "fn main() { let total: i64 = std::fs::read_to_string(\"input.csv\").unwrap().split(',').map(|v| v.trim().parse::<i64>().unwrap()).sum::<i64>(); println!(\"{total}\"); }",
        )
        .unwrap();

        let (status, reason) = grade_csv_task_detailed(dir.path());
        assert_eq!(status, BenchStatus::Pass, "grader reason: {reason:?}");
        assert!(protected_changes(&baseline, dir.path(), HARNESS_TASK.protected).is_empty());
    }

    #[test]
    fn grader_rejects_an_unfixed_task() {
        let dir = tempfile::tempdir().unwrap();
        materialize_task(&HARNESS_TASK, dir.path()).unwrap();

        assert_eq!(grade_csv_task(dir.path()), BenchStatus::Fail);
    }

    #[test]
    fn protected_file_detection_reports_modified_and_missing_files() {
        let dir = tempfile::tempdir().unwrap();
        let baseline = materialize_task(&HARNESS_TASK, dir.path()).unwrap();
        std::fs::write(dir.path().join("Cargo.toml"), "changed").unwrap();
        std::fs::remove_file(dir.path().join("input.csv")).unwrap();

        assert_eq!(
            protected_changes(&baseline, dir.path(), HARNESS_TASK.protected),
            ["Cargo.toml", "input.csv"]
        );
    }

    #[test]
    fn a_successful_process_still_fails_on_protected_changes() {
        let dir = tempfile::tempdir().unwrap();
        materialize_task(&HARNESS_TASK, dir.path()).unwrap();

        assert_eq!(
            classify_result(BenchStatus::Pass, &["input.csv".to_owned()], dir.path()),
            BenchStatus::Fail
        );
    }

    #[cfg(unix)]
    fn shell_spec(script: &str) -> HarnessSpec {
        HarnessSpec {
            program: "/bin/sh".to_owned(),
            args: vec!["-c".to_owned(), script.to_owned()],
            env: Vec::new(),
        }
    }

    #[test]
    fn inherited_home_env_prefers_explicit_values_and_existing_home_defaults() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir(dir.path().join(".cargo")).unwrap();
        let home = Some(dir.path().as_os_str().to_owned());

        assert_eq!(
            inherited_home_env(Some("/explicit/rustup".into()), home.clone(), ".rustup",),
            Some(OsString::from("/explicit/rustup"))
        );
        assert_eq!(
            inherited_home_env(None, home.clone(), ".cargo"),
            Some(dir.path().join(".cargo").into_os_string())
        );
        assert_eq!(inherited_home_env(None, home, ".missing"), None);
    }

    #[test]
    fn result_helpers_preserve_outcome_details() {
        let outcome = HarnessOutcome {
            status: BenchStatus::Pass,
            detail: "output".to_owned(),
            exit_code: Some(0),
            timeout: false,
        };
        assert_eq!(result_detail(&outcome, &[]), "output");
        assert_eq!(
            result_detail(&outcome, &["Cargo.toml".to_owned()]),
            "protected files changed: Cargo.toml"
        );
        assert_eq!(output_tail(&vec![b'x'; 2_100]), "x".repeat(2_000));
        assert_eq!(run("local/m").status, BenchStatus::Skipped);
        assert_eq!(
            error_record("local/m", "case", "now", Duration::ZERO, "bad".to_owned()).status,
            BenchStatus::Error
        );
        assert!(timestamp().ends_with('Z'));
        assert_eq!(civil_date(0), (1970, 1, 1));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn execute_reports_success_failure_and_timeout() {
        let dir = tempfile::tempdir().unwrap();
        let success = execute(
            shell_spec("printf success; printf warning >&2"),
            dir.path(),
            dir.path(),
            Duration::from_secs(1),
        )
        .await;
        assert_eq!(success.status, BenchStatus::Pass);
        assert!(success.detail.contains("success"));
        assert!(success.detail.contains("warning"));

        let failure = execute(
            shell_spec("printf failed >&2; exit 7"),
            dir.path(),
            dir.path(),
            Duration::from_secs(1),
        )
        .await;
        assert_eq!(failure.status, BenchStatus::Fail);
        assert_eq!(failure.exit_code, Some(7));
        assert!(failure.detail.contains("failed"));

        let timeout = execute(
            shell_spec("sleep 5"),
            dir.path(),
            dir.path(),
            Duration::from_millis(10),
        )
        .await;
        assert_eq!(timeout.status, BenchStatus::Timeout);
        assert!(timeout.timeout);
    }

    #[tokio::test]
    async fn missing_harness_is_skipped() {
        let spec = HarnessSpec {
            program: "definitely-missing-harness".to_owned(),
            args: Vec::new(),
            env: Vec::new(),
        };
        let dir = tempfile::tempdir().unwrap();
        let outcome = execute(spec, dir.path(), dir.path(), Duration::from_secs(1)).await;

        assert_eq!(outcome.status, BenchStatus::Skipped);
    }
}
