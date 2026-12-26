use std::path::{Path, PathBuf};

use serde::Deserialize;

use crate::consts::{DEFAULT_GH_PATH, GITHUB_REPO, VERSION};
use crate::dependencies::state::AppState;
use crate::services::gh_cli::{GhCli, GhOutcome};
use crate::services::process_gh_cli::ProcessGhCli;
use crate::services::source_install;
use crate::services::update_level::UpdateLevel;
use crate::services::update_status::{InstallPath, UpdateChange, UpdateResultKind};

#[derive(Deserialize)]
struct Release {
    tag_name: String,
    #[serde(default)]
    draft: bool,
    #[serde(default)]
    prerelease: bool,
    assets: Vec<Asset>,
}

#[derive(Deserialize)]
struct Asset {
    name: String,
    browser_download_url: String,
    /// GitHub reports `uploaded` once the upload is complete; a usable asset also has a positive size.
    #[serde(default)]
    state: Option<String>,
    #[serde(default)]
    size: Option<u64>,
}

impl Asset {
    fn is_complete(&self) -> bool {
        self.state.as_deref() == Some("uploaded") && self.size.is_some_and(|size| size > 0)
    }
}

#[derive(Deserialize)]
struct CompareResponse {
    commits: Vec<CompareCommit>,
    #[serde(default)]
    total_commits: Option<usize>,
}

#[derive(Deserialize)]
struct CompareCommit {
    sha: String,
    html_url: String,
    commit: CompareCommitBody,
    author: Option<CompareAuthor>,
}

#[derive(Deserialize)]
struct CompareCommitBody {
    message: String,
}

#[derive(Deserialize)]
struct CompareAuthor {
    login: String,
}

const MAX_CHANGES: usize = 100;
const MAX_RELEASE_PAGES: usize = 10;

/// The `rel="next"` link of a GitHub list response, kept only when it stays on the API origin.
fn next_page(headers: &reqwest::header::HeaderMap, origin: &reqwest::Url) -> Option<reqwest::Url> {
    let link = headers.get(reqwest::header::LINK)?.to_str().ok()?;
    let target = link.split(',').find_map(|part| {
        let (url, rel) = part.split_once(';')?;
        rel.contains("rel=\"next\"").then(|| {
            url.trim()
                .trim_start_matches('<')
                .trim_end_matches('>')
                .to_string()
        })
    })?;
    let url = reqwest::Url::parse(&target).ok()?;
    (url.scheme() == origin.scheme()
        && url.host_str() == origin.host_str()
        && url.port_or_known_default() == origin.port_or_known_default())
    .then_some(url)
}

/// Distinguishes "a new build/binary was put in place" from "nothing changed",
/// so the auto-update loop only restarts when an update was really applied.
#[derive(Debug, PartialEq)]
pub enum UpdateOutcome {
    Applied,
    AlreadyUpToDate,
}

/// `llm-hub update`: source checkouts update via `git pull` + `cargo build`,
/// everything else via the latest GitHub release binary.
pub async fn self_update() -> Result<UpdateOutcome, String> {
    let current = crate::utils::exe::current_exe_resolved().map_err(|e| e.to_string())?;
    let level = crate::services::update_level::UpdateLevel::from_env()?;
    Updater::system(current, level).self_update().await
}

/// The report from one update check.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CheckReport {
    pub latest_version: Option<String>,
    pub kind: UpdateResultKind,
    pub message: String,
    pub changes: Vec<UpdateChange>,
    pub changes_truncated: usize,
    pub compare_url: String,
    pub last_install_path: Option<InstallPath>,
}

/// Checks at startup and at the live configured schedule. It never blocks serving.
pub fn spawn_auto_update(state: AppState) {
    tokio::spawn(async move {
        loop {
            let config = state.config();
            let schedule =
                crate::services::update_schedule::UpdateSchedule::parse(&config.update_schedule);
            let apply = config.auto_update;
            drop(config);
            check_now(&state, apply).await;
            match schedule.and_then(|schedule| schedule.next_after(std::time::SystemTime::now())) {
                Ok(next) => {
                    state.update_status().set_next_check_at(
                        next.duration_since(std::time::SystemTime::UNIX_EPOCH)
                            .ok()
                            .and_then(|duration| u64::try_from(duration.as_millis()).ok()),
                    );
                    match next.duration_since(std::time::SystemTime::now()) {
                        Ok(delay) => {
                            let schedule_notify = state.update_schedule_notify();
                            tokio::select! {
                                () = tokio::time::sleep(delay) => {}
                                () = schedule_notify.notified() => {}
                            }
                        }
                        Err(_) => tokio::task::yield_now().await,
                    }
                }
                Err(error) => {
                    state.update_status().set_next_check_at(None);
                    tracing::warn!(%error, "cannot schedule the next update check");
                    tokio::time::sleep(std::time::Duration::from_hours(1)).await;
                }
            }
        }
    });
}

/// Returns the next configured update-check time as Unix milliseconds.
pub fn next_check_at(schedule: &str) -> Option<u64> {
    crate::services::update_schedule::UpdateSchedule::parse(schedule)
        .ok()?
        .next_after(std::time::SystemTime::now())
        .ok()?
        .duration_since(std::time::SystemTime::UNIX_EPOCH)
        .ok()
        .and_then(|duration| u64::try_from(duration.as_millis()).ok())
}

/// Runs one update check unless another check already owns the guard.
pub async fn check_now(state: &AppState, apply: bool) -> bool {
    let Some(_guard) = state.update_status().check_guard() else {
        return false;
    };
    let report = match crate::utils::exe::current_exe_resolved() {
        Ok(current) => {
            Updater::system(current, state.config().update_level)
                .check_and_maybe_update(apply, state.restart_notify().as_ref())
                .await
        }
        Err(error) => CheckReport {
            latest_version: None,
            kind: UpdateResultKind::Failed,
            message: format!("update check failed: {error}"),
            changes: Vec::new(),
            changes_truncated: 0,
            compare_url: String::new(),
            last_install_path: None,
        },
    };
    state.update_status().record(
        report.latest_version,
        report.kind,
        report.message,
        report.changes,
        report.changes_truncated,
        report.compare_url,
        report.last_install_path,
    );
    true
}

/// Runs git and cargo inside the source checkout.
trait RepoCommands {
    async fn run(
        &self,
        repo: &Path,
        program: &'static str,
        args: &'static [&'static str],
        failure_hint: &'static str,
    ) -> Result<(), String>;

    async fn capture_git(
        &self,
        repo: &Path,
        args: &'static [&'static str],
    ) -> Result<String, String>;
}

/// Spawns the real git and cargo.
struct SystemCommands;

impl RepoCommands for SystemCommands {
    async fn run(
        &self,
        repo: &Path,
        program: &'static str,
        args: &'static [&'static str],
        failure_hint: &'static str,
    ) -> Result<(), String> {
        run_in_repo(repo, program, args, failure_hint).await
    }

    async fn capture_git(
        &self,
        repo: &Path,
        args: &'static [&'static str],
    ) -> Result<String, String> {
        git_capture(repo, args).await
    }
}

/// The running binary, where releases come from, and how git/cargo and the
/// supervisor check are reached.
struct Updater<C> {
    current: PathBuf,
    latest_release_url: String,
    compare_url: String,
    /// How far the update may move from the running version.
    level: UpdateLevel,
    commands: C,
    /// The token for GitHub API calls. Anonymous calls share 60 requests per hour per IP.
    github_token: fn() -> futures_util::future::BoxFuture<'static, Option<String>>,
    is_supervised: fn() -> bool,
    handover: fn() -> futures_util::future::BoxFuture<'static, Result<(), String>>,
}

impl Updater<SystemCommands> {
    fn system(current: PathBuf, level: UpdateLevel) -> Self {
        Self {
            current,
            latest_release_url: format!(
                "https://api.github.com/repos/{GITHUB_REPO}/releases?per_page=100"
            ),
            compare_url: format!("https://api.github.com/repos/{GITHUB_REPO}/compare"),
            level,
            commands: SystemCommands,
            github_token: || Box::pin(system_github_token()),
            is_supervised: crate::services::restart::is_supervised,
            handover: || Box::pin(crate::services::handover::handover_if_running()),
        }
    }
}

impl CheckReport {
    fn new(latest_version: Option<String>, kind: UpdateResultKind, message: String) -> Self {
        Self {
            latest_version,
            kind,
            message,
            changes: Vec::new(),
            changes_truncated: 0,
            compare_url: String::new(),
            last_install_path: None,
        }
    }
}

impl<C: RepoCommands> Updater<C> {
    async fn self_update(&self) -> Result<UpdateOutcome, String> {
        if let Some(repo) = source_install::find_source_repo(&self.current) {
            return self.update_from_source(&repo).await;
        }

        let Some(release) = self.fetch_latest().await? else {
            println!(
                "no release inside the {} update level; waiting",
                self.level.as_str()
            );
            return Ok(UpdateOutcome::AlreadyUpToDate);
        };
        let latest = release_version_tag(&release.tag_name);
        if latest == release_version() {
            println!("already up to date (v{VERSION})");
            return Ok(UpdateOutcome::AlreadyUpToDate);
        }
        let Some(asset) = release
            .assets
            .iter()
            .find(|a| a.name == expected_asset_name() && a.is_complete())
        else {
            return Err(format!(
                "no release asset named {} in v{latest}",
                expected_asset_name()
            ));
        };

        println!("updating v{VERSION} -> v{latest} ...");
        let bytes = http_client()?
            .get(&asset.browser_download_url)
            .send()
            .await
            .map_err(|e| e.to_string())?
            .error_for_status()
            .map_err(|e| e.to_string())?
            .bytes()
            .await
            .map_err(|e| e.to_string())?;

        if bytes.is_empty() {
            return Err(format!("empty download of {}", asset.name));
        }
        if asset.size.is_some_and(|size| size != bytes.len() as u64) {
            return Err(format!(
                "incomplete download of {}: expected {} bytes, got {}",
                asset.name,
                asset.size.unwrap_or_default(),
                bytes.len()
            ));
        }
        replace_binary(&self.current, &bytes)?;
        println!("updated to v{latest} — restart llm-hub to use it");
        Ok(UpdateOutcome::Applied)
    }

    async fn check_and_maybe_update(
        &self,
        auto_update_enabled: bool,
        restart_notify: &tokio::sync::Notify,
    ) -> CheckReport {
        if let Some(repo) = source_install::find_source_repo(&self.current) {
            return self
                .check_source_update(auto_update_enabled, restart_notify, &repo)
                .await;
        }

        let Some(release) = (match self.eligible_release().await {
            Ok(release) => release,
            Err(report) => return report,
        }) else {
            return CheckReport::new(
                None,
                UpdateResultKind::Skipped,
                format!("no release inside the {} update level", self.level.as_str()),
            );
        };
        let latest = release_version_tag(&release.tag_name);
        if latest == release_version() {
            return CheckReport::new(
                Some(latest),
                UpdateResultKind::UpToDate,
                format!("running v{VERSION}, the latest version"),
            );
        }
        let change_info = self.fetch_changes(&release.tag_name).await;
        if !auto_update_enabled {
            tracing::info!(
                "new version available: v{latest} (running v{VERSION}) — run `llm-hub update`"
            );
            return available_report(&latest, change_info);
        }
        self.finish_release_update(latest, change_info).await
    }

    async fn finish_release_update(&self, latest: String, change_info: ChangeInfo) -> CheckReport {
        match self.self_update().await {
            Err(error) => {
                tracing::warn!("auto-update to v{latest} failed: {error}");
                with_changes(
                    CheckReport::new(
                        Some(latest.clone()),
                        UpdateResultKind::Failed,
                        format!("update to v{latest} failed: {error}"),
                    ),
                    change_info,
                )
            }
            Ok(UpdateOutcome::AlreadyUpToDate) => {
                tracing::debug!(
                    "no update to apply (running v{VERSION}, latest release v{latest})"
                );
                CheckReport::new(
                    Some(latest),
                    UpdateResultKind::UpToDate,
                    format!("running v{VERSION}, the latest version"),
                )
            }
            Ok(UpdateOutcome::Applied) => self.applied_release_report(latest, change_info).await,
        }
    }

    async fn applied_release_report(&self, latest: String, change_info: ChangeInfo) -> CheckReport {
        let supervised = (self.is_supervised)();
        let handover = if supervised {
            (self.handover)().await
        } else {
            tracing::info!("updated to v{latest} with a binary swap; restart llm-hub to use it");
            Ok(())
        };
        let (kind, message, install_path) = match handover {
            Ok(()) if supervised => (
                UpdateResultKind::Applied,
                format!("updated to v{latest} using handover"),
                InstallPath::Handover,
            ),
            Ok(()) => (
                UpdateResultKind::Applied,
                format!("updated to v{latest} using swap"),
                InstallPath::Swap,
            ),
            Err(error) => (
                UpdateResultKind::Failed,
                format!("updated to v{latest}, but service handover failed: {error}"),
                InstallPath::Handover,
            ),
        };
        let mut report = with_changes(CheckReport::new(Some(latest), kind, message), change_info);
        report.last_install_path = Some(install_path);
        report
    }

    async fn eligible_release(&self) -> Result<Option<Release>, CheckReport> {
        match self.fetch_latest().await {
            Ok(release) => Ok(release),
            Err(error) => {
                tracing::debug!("update check failed: {error}");
                Err(CheckReport::new(
                    None,
                    UpdateResultKind::Failed,
                    format!("update check failed: {error}"),
                ))
            }
        }
    }

    /// Source installs are stale when upstream has new commits, not when a new
    /// release tag exists — so they get their own check that skips the tag gate.
    async fn check_source_update(
        &self,
        auto_update_enabled: bool,
        restart_notify: &tokio::sync::Notify,
        repo: &Path,
    ) -> CheckReport {
        if !auto_update_enabled {
            tracing::debug!("auto-update disabled — run `llm-hub update` to pull + rebuild");
            return CheckReport::new(
                None,
                UpdateResultKind::Skipped,
                "source checkout updates require Install now".into(),
            );
        }
        match self.worktree_dirty(repo).await {
            Err(error) => {
                tracing::debug!("source auto-update skipped: {error}");
                return CheckReport::new(
                    None,
                    UpdateResultKind::Failed,
                    format!("source update check failed: {error}"),
                );
            }
            Ok(true) => {
                tracing::info!(
                    "source auto-update skipped: uncommitted changes in {} — commit/stash them or run `llm-hub update`",
                    repo.display()
                );
                return CheckReport::new(
                    None,
                    UpdateResultKind::Skipped,
                    "source update skipped because the checkout has uncommitted changes".into(),
                );
            }
            Ok(false) => {}
        }
        match self.update_from_source(repo).await {
            Err(error) => {
                tracing::warn!("source auto-update failed: {error}");
                CheckReport::new(
                    None,
                    UpdateResultKind::Failed,
                    format!("source update failed: {error}"),
                )
            }
            Ok(UpdateOutcome::AlreadyUpToDate) => {
                tracing::debug!("source checkout already up to date");
                CheckReport::new(
                    None,
                    UpdateResultKind::UpToDate,
                    "source checkout is up to date".into(),
                )
            }
            Ok(UpdateOutcome::Applied) => {
                let supervised = (self.is_supervised)();
                let handover = if supervised {
                    (self.handover)().await
                } else {
                    Ok(())
                };
                let (kind, message, install_path) = match handover {
                    Ok(()) if supervised => (
                        UpdateResultKind::Applied,
                        "updated from source using handover".into(),
                        Some(InstallPath::Handover),
                    ),
                    Ok(()) => (
                        UpdateResultKind::Applied,
                        "updated from source using swap".into(),
                        Some(InstallPath::Swap),
                    ),
                    Err(error) => (
                        UpdateResultKind::Failed,
                        format!("updated from source, but service handover failed: {error}"),
                        Some(InstallPath::Handover),
                    ),
                };
                let mut report = CheckReport::new(None, kind, message);
                report.last_install_path = install_path;
                let _ = restart_notify;
                report
            }
        }
    }

    /// Update path for git/source installs: fast-forward the checkout, rebuild,
    /// and make sure the running binary path ends up with the fresh build.
    async fn update_from_source(&self, repo: &Path) -> Result<UpdateOutcome, String> {
        println!(
            "source install detected at {} — updating via git pull + cargo build ...",
            repo.display()
        );
        self.commands
            .run(repo, "git", &["pull", "--ff-only"], PULL_HINT)
            .await?;
        let head = self.git_head(repo).await?;
        if installed_head(repo).as_deref() == Some(head.as_str()) {
            println!("source checkout already up to date");
            return Ok(UpdateOutcome::AlreadyUpToDate);
        }
        let built = repo.join("target").join("release").join(binary_name());
        let set_aside = set_aside_if_running_build(&self.current, &built)?;
        if let Err(e) = self
            .commands
            .run(repo, "cargo", &["build", "--release"], BUILD_HINT)
            .await
        {
            restore_set_aside(set_aside.as_deref(), &built);
            return Err(e);
        }

        if !is_same_file(&self.current, &built) {
            let bytes = std::fs::read(&built)
                .map_err(|e| format!("read fresh build {} failed: {e}", built.display()))?;
            replace_binary(&self.current, &bytes)?;
        }
        record_installed_head(repo, &head);
        println!("updated from source — restart llm-hub to use it");
        Ok(UpdateOutcome::Applied)
    }

    /// Current commit of the checkout, recorded so a later check can tell whether
    /// the installed binary is built from HEAD.
    async fn git_head(&self, repo: &Path) -> Result<String, String> {
        let stdout = self
            .commands
            .capture_git(repo, &["rev-parse", "HEAD"])
            .await?;
        Ok(stdout.trim().to_string())
    }

    /// The background loop never pulls over uncommitted work; a human running
    /// `llm-hub update` still can (git itself surfaces any conflict).
    async fn worktree_dirty(&self, repo: &Path) -> Result<bool, String> {
        let stdout = self
            .commands
            .capture_git(repo, &["status", "--porcelain"])
            .await?;
        Ok(!stdout.trim().is_empty())
    }

    /// Sends a GitHub API request with the token, and again without it when GitHub rejects the token.
    async fn api_get(
        &self,
        client: &reqwest::Client,
        url: reqwest::Url,
    ) -> Result<reqwest::Response, String> {
        if let Some(token) = (self.github_token)().await {
            let response = client
                .get(url.clone())
                .bearer_auth(token)
                .send()
                .await
                .map_err(|e| e.to_string())?;
            if response.status() != reqwest::StatusCode::UNAUTHORIZED {
                return Ok(response);
            }
        }
        client.get(url).send().await.map_err(|e| e.to_string())
    }

    async fn fetch_latest(&self) -> Result<Option<Release>, String> {
        let client = http_client()?;
        let origin = reqwest::Url::parse(&self.latest_release_url).map_err(|e| e.to_string())?;
        let mut url = origin.clone();
        let mut best: Option<Release> = None;
        for _ in 0..MAX_RELEASE_PAGES {
            let response = self
                .api_get(&client, url.clone())
                .await?
                .error_for_status()
                .map_err(|e| e.to_string())?;
            let next = next_page(response.headers(), &origin);
            let mut releases = response
                .json::<Vec<Release>>()
                .await
                .map_err(|e| e.to_string())?;
            // Keep the best candidate of every page: an older-created release can hold a higher version.
            releases.extend(best.take());
            best = select_release(
                self.level,
                release_version(),
                releases,
                &expected_asset_name(),
            );
            match next {
                Some(next) => url = next,
                None => break,
            }
        }
        Ok(best)
    }

    async fn fetch_changes(&self, latest_tag: &str) -> ChangeInfo {
        let current_tag = format!("v{}", release_version());
        let compare_url =
            format!("https://github.com/{GITHUB_REPO}/compare/{current_tag}...{latest_tag}");
        let api_url = format!(
            "{}/{current_tag}...{latest_tag}?per_page={MAX_CHANGES}",
            self.compare_url
        );
        let result = async {
            let url = reqwest::Url::parse(&api_url).map_err(|error| error.to_string())?;
            let response = self
                .api_get(&http_client()?, url)
                .await?
                .error_for_status()
                .map_err(|error| error.to_string())?;
            response
                .json::<CompareResponse>()
                .await
                .map_err(|error| error.to_string())
        }
        .await;
        match result {
            Ok(compare) => {
                let total = compare.total_commits.unwrap_or(compare.commits.len());
                let changes = compare
                    .commits
                    .into_iter()
                    .take(MAX_CHANGES)
                    .map(|commit| UpdateChange {
                        subject: commit
                            .commit
                            .message
                            .lines()
                            .next()
                            .unwrap_or_default()
                            .into(),
                        sha: commit.sha.chars().take(7).collect(),
                        author: commit.author.map(|author| author.login),
                        url: commit.html_url,
                    })
                    .collect::<Vec<_>>();
                ChangeInfo {
                    changes_truncated: total.saturating_sub(changes.len()),
                    changes,
                    compare_url,
                }
            }
            Err(error) => {
                tracing::debug!(%error, "cannot fetch update comparison");
                ChangeInfo {
                    changes: Vec::new(),
                    changes_truncated: 0,
                    compare_url,
                }
            }
        }
    }
}

#[derive(Debug)]
struct ChangeInfo {
    changes: Vec<UpdateChange>,
    changes_truncated: usize,
    compare_url: String,
}

/// The highest stable release this level allows that can install on this platform.
/// A newer release without `asset_name` is skipped; the running version needs no asset.
/// Both the check and the install path use this one rule.
fn select_release(
    level: UpdateLevel,
    current: &str,
    releases: Vec<Release>,
    asset_name: &str,
) -> Option<Release> {
    let installable: Vec<Release> = releases
        .into_iter()
        .filter(|release| !release.draft && !release.prerelease)
        .filter(|release| {
            release_version_tag(&release.tag_name) == current
                || release
                    .assets
                    .iter()
                    .any(|a| a.name == asset_name && a.is_complete())
        })
        .collect();
    let index = level.newest(
        current,
        installable.iter().map(|release| release.tag_name.as_str()),
    )?;
    installable.into_iter().nth(index)
}

fn available_report(latest: &str, change_info: ChangeInfo) -> CheckReport {
    with_changes(
        CheckReport::new(
            Some(latest.to_owned()),
            UpdateResultKind::Available,
            format!("v{latest} is available"),
        ),
        change_info,
    )
}

fn with_changes(mut report: CheckReport, change_info: ChangeInfo) -> CheckReport {
    report.changes = change_info.changes;
    report.changes_truncated = change_info.changes_truncated;
    report.compare_url = change_info.compare_url;
    report
}

/// The commit the currently installed binary was built from. Kept in a marker
/// file (not just pre/post-pull HEAD comparison) so a failed build retries on
/// the next attempt instead of being mistaken for "already up to date".
fn installed_head_marker(repo: &Path) -> PathBuf {
    repo.join("target").join(".llm-hub-installed-head")
}

fn installed_head(repo: &Path) -> Option<String> {
    let head = std::fs::read_to_string(installed_head_marker(repo)).ok()?;
    Some(head.trim().to_string())
}

fn record_installed_head(repo: &Path, head: &str) {
    let marker = installed_head_marker(repo);
    if let Err(e) = std::fs::write(&marker, head) {
        tracing::debug!(
            "failed to record installed commit at {}: {e}",
            marker.display()
        );
    }
}

async fn git_capture(repo: &Path, args: &'static [&'static str]) -> Result<String, String> {
    let repo = repo.to_path_buf();
    tokio::task::spawn_blocking(move || {
        let output = std::process::Command::new("git")
            .args(args)
            .current_dir(&repo)
            .output()
            .map_err(|e| {
                if e.kind() == std::io::ErrorKind::NotFound {
                    "git not found on PATH — required to update a source install".to_string()
                } else {
                    format!("failed to run git: {e}")
                }
            })?;
        if !output.status.success() {
            return Err(format!(
                "`git {}` failed ({}) in {}",
                args.join(" "),
                output.status,
                repo.display()
            ));
        }
        Ok(String::from_utf8_lossy(&output.stdout).into_owned())
    })
    .await
    .map_err(|e| e.to_string())?
}

const PULL_HINT: &str = "commit/stash local changes or reset a diverged branch, then retry";
const BUILD_HINT: &str = "fix the build in the checkout, then retry";

/// Runs `program args..` inside the repo with inherited stdio so the user
/// sees git/cargo progress. Distinguishes missing tools from failed runs.
async fn run_in_repo(
    repo: &Path,
    program: &'static str,
    args: &'static [&'static str],
    failure_hint: &'static str,
) -> Result<(), String> {
    let repo = repo.to_path_buf();
    tokio::task::spawn_blocking(move || {
        let status = std::process::Command::new(program)
            .args(args)
            .current_dir(&repo)
            .status()
            .map_err(|e| {
                if e.kind() == std::io::ErrorKind::NotFound {
                    format!("{program} not found on PATH — required to update a source install")
                } else {
                    format!("failed to run {program}: {e}")
                }
            })?;
        if status.success() {
            return Ok(());
        }
        Err(format!(
            "`{program} {}` failed ({status}) in {} — {failure_hint}",
            args.join(" "),
            repo.display()
        ))
    })
    .await
    .map_err(|e| e.to_string())?
}

fn binary_name() -> String {
    format!("llm-hub{}", std::env::consts::EXE_SUFFIX)
}

fn is_same_file(a: &Path, b: &Path) -> bool {
    match (std::fs::canonicalize(a), std::fs::canonicalize(b)) {
        (Ok(a), Ok(b)) => a == b,
        _ => false,
    }
}

/// `GITHUB_TOKEN`, else what gh gives. The service `PATH` can lack gh, so the Copilot gh path counts.
async fn system_github_token() -> Option<String> {
    if let Some(token) = std::env::var("GITHUB_TOKEN").ok().filter(|t| !t.is_empty()) {
        return Some(token);
    }
    let gh_path = std::env::var("LLM_HUB_COPILOT_GH_PATH")
        .ok()
        .filter(|path| !path.is_empty())
        .unwrap_or_else(|| DEFAULT_GH_PATH.to_string());
    match ProcessGhCli.auth_token(&gh_path, "github.com", None).await {
        GhOutcome::Token(token) => Some(token),
        GhOutcome::NotInstalled | GhOutcome::Failed(_) => None,
    }
}

fn http_client() -> Result<reqwest::Client, String> {
    crate::services::http_client::builder()
        .user_agent(format!("llm-hub/{VERSION}"))
        .build()
        .map_err(|e| e.to_string())
}

fn expected_asset_name() -> String {
    asset_name_for(
        std::env::consts::OS,
        std::env::consts::ARCH,
        std::env::consts::EXE_SUFFIX,
    )
}

fn asset_name_for(os: &str, arch: &str, suffix: &str) -> String {
    format!("llm-hub-{os}-{arch}{suffix}")
}

/// Writes the new binary next to the current one, then atomically renames
/// over it. The running process keeps executing the old inode.
#[cfg(not(windows))]
fn replace_binary(current: &Path, bytes: &[u8]) -> Result<(), String> {
    let tmp = current.with_extension("update-tmp");
    std::fs::write(&tmp, bytes).map_err(|e| format!("write update failed: {e}"))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o755))
            .map_err(|e| format!("chmod failed: {e}"))?;
    }
    std::fs::rename(&tmp, current).map_err(|e| format!("replace binary failed: {e}"))
}

/// Windows refuses to overwrite a running executable but lets it be renamed,
/// so the running file moves aside before the new one takes its path.
#[cfg(windows)]
fn replace_binary(current: &Path, bytes: &[u8]) -> Result<(), String> {
    let tmp = current.with_extension("update-tmp");
    std::fs::write(&tmp, bytes).map_err(|e| format!("write update failed: {e}"))?;
    let aside = move_aside(current)?;
    if let Err(e) = std::fs::rename(&tmp, current) {
        restore_set_aside(Some(&aside), current);
        return Err(format!("replace binary failed: {e}"));
    }
    Ok(())
}

/// Cargo cannot write `target/release/llm-hub.exe` on Windows while that file
/// runs, so a hub running its own build moves it aside first.
#[cfg(windows)]
fn set_aside_if_running_build(current: &Path, built: &Path) -> Result<Option<PathBuf>, String> {
    if !is_same_file(current, built) {
        return Ok(None);
    }
    move_aside(current).map(Some)
}

#[cfg(not(windows))]
#[allow(
    clippy::unnecessary_wraps,
    reason = "Matches the Windows variant, which can fail"
)]
fn set_aside_if_running_build(_current: &Path, _built: &Path) -> Result<Option<PathBuf>, String> {
    Ok(None)
}

#[cfg(windows)]
fn move_aside(running: &Path) -> Result<PathBuf, String> {
    let aside = running.with_extension("old.exe");
    if aside.exists() {
        std::fs::remove_file(&aside).map_err(|e| {
            format!(
                "cannot remove {} from the previous update (restart llm-hub, then retry): {e}",
                aside.display()
            )
        })?;
    }
    std::fs::rename(running, &aside)
        .map_err(|e| format!("cannot move the running binary aside: {e}"))?;
    Ok(aside)
}

/// Puts a set-aside binary back when nothing replaced it, so the path still runs.
fn restore_set_aside(aside: Option<&Path>, original: &Path) {
    let Some(aside) = aside else {
        return;
    };
    if original.exists() {
        return;
    }
    if let Err(e) = std::fs::rename(aside, original) {
        tracing::warn!(
            "cannot move {} back to {}: {e}",
            aside.display(),
            original.display()
        );
    }
}

/// The release this build is based on: `0.1.30+3.g842543c` is a local build on
/// top of release `0.1.30`, so the update check compares `0.1.30`.
pub(crate) fn release_version() -> &'static str {
    VERSION.split_once('+').map_or(VERSION, |(base, _)| base)
}

fn release_version_tag(tag_name: &str) -> String {
    tag_name.trim_start_matches('v').to_string()
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;

    use futures_util::FutureExt;
    use serde_json::json;
    use tokio::sync::Notify;
    use wiremock::matchers::{header, method, path, path_regex};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    use super::*;

    const NEWER_TAG: &str = "v999.0.0";
    const HEAD: &str = "4b308469e56ff60351020aa8fcec2fcf6eae5387";

    struct FakeCommands {
        head: Option<&'static str>,
        status: Option<&'static str>,
        failing_program: Option<&'static str>,
        build: Option<&'static [u8]>,
        calls: Mutex<Vec<String>>,
    }

    impl FakeCommands {
        fn clean() -> Self {
            Self {
                head: Some(HEAD),
                status: Some(""),
                failing_program: None,
                build: Some(b"fresh build"),
                calls: Mutex::new(Vec::new()),
            }
        }

        fn calls(&self) -> Vec<String> {
            self.calls.lock().unwrap().clone()
        }
    }

    impl RepoCommands for FakeCommands {
        async fn run(
            &self,
            repo: &Path,
            program: &'static str,
            args: &'static [&'static str],
            failure_hint: &'static str,
        ) -> Result<(), String> {
            self.calls
                .lock()
                .unwrap()
                .push(format!("{program} {}", args.join(" ")));
            if self.failing_program == Some(program) {
                return Err(format!("{program} failed — {failure_hint}"));
            }
            if let ("cargo", Some(build)) = (program, self.build) {
                let release = repo.join("target").join("release");
                std::fs::create_dir_all(&release).unwrap();
                std::fs::write(release.join(binary_name()), build).unwrap();
            }
            Ok(())
        }

        async fn capture_git(
            &self,
            _repo: &Path,
            args: &'static [&'static str],
        ) -> Result<String, String> {
            let command = format!("git {}", args.join(" "));
            self.calls.lock().unwrap().push(command.clone());
            let reply = match args {
                ["rev-parse", "HEAD"] => self.head.map(|head| format!("{head}\n")),
                ["status", "--porcelain"] => self.status.map(str::to_string),
                _ => panic!("unexpected git call: {command}"),
            };
            reply.ok_or_else(|| format!("`{command}` failed"))
        }
    }

    fn supervised() -> bool {
        true
    }

    fn unsupervised() -> bool {
        false
    }

    fn updater(
        current: PathBuf,
        latest_release_url: String,
        commands: FakeCommands,
        is_supervised: fn() -> bool,
    ) -> Updater<FakeCommands> {
        Updater {
            compare_url: latest_release_url
                .split_once("/releases")
                .map_or_else(String::new, |(base, _)| format!("{base}/compare")),
            current,
            latest_release_url,
            level: UpdateLevel::Major,
            commands,
            github_token: || Box::pin(async { None }),
            is_supervised,
            handover: || Box::pin(async { Ok(()) }),
        }
    }

    fn installed_binary(dir: &Path, contents: &[u8]) -> PathBuf {
        let bin = dir.join("bin");
        std::fs::create_dir_all(&bin).unwrap();
        let current = bin.join(binary_name());
        std::fs::write(&current, contents).unwrap();
        current
    }

    fn source_checkout(dir: &Path) -> PathBuf {
        let repo = dir.join("llm-hub");
        std::fs::create_dir_all(repo.join(".git")).unwrap();
        std::fs::write(
            repo.join("Cargo.toml"),
            "[package]\nname = \"llm-hub\"\nversion = \"0.1.0\"\n",
        )
        .unwrap();
        repo
    }

    fn release_updater(
        dir: &Path,
        server: &MockServer,
        is_supervised: fn() -> bool,
    ) -> Updater<FakeCommands> {
        updater(
            installed_binary(dir, b"old binary"),
            format!("{}/releases", server.uri()),
            FakeCommands::clean(),
            is_supervised,
        )
    }

    fn source_updater(
        repo: &Path,
        commands: FakeCommands,
        is_supervised: fn() -> bool,
    ) -> Updater<FakeCommands> {
        updater(
            installed_binary(repo, b"old binary"),
            String::new(),
            commands,
            is_supervised,
        )
    }

    async fn serve_release(server: &MockServer, tag: &str, asset_name: &str) {
        Mock::given(method("GET"))
            .and(path("/releases"))
            .and(header("user-agent", format!("llm-hub/{VERSION}").as_str()))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!([{
                "tag_name": tag,
                "assets": [{
                    "name": asset_name,
                    "browser_download_url": format!("{}/download/asset", server.uri()),
                    "state": "uploaded", "size": 10,
                }],
            }])))
            .mount(server)
            .await;
    }

    async fn serve_release_list(server: &MockServer, releases: serde_json::Value) {
        Mock::given(method("GET"))
            .and(path("/releases"))
            .and(header("user-agent", format!("llm-hub/{VERSION}").as_str()))
            .respond_with(ResponseTemplate::new(200).set_body_json(releases))
            .mount(server)
            .await;
    }

    async fn serve_asset(server: &MockServer, response: ResponseTemplate) {
        Mock::given(method("GET"))
            .and(path("/download/asset"))
            .respond_with(response)
            .mount(server)
            .await;
    }

    fn current_tag() -> String {
        format!("v{}", release_version())
    }

    fn restarted(notify: &Notify) -> bool {
        notify.notified().now_or_never().is_some()
    }

    fn read(path: &Path) -> Vec<u8> {
        std::fs::read(path).unwrap()
    }

    #[tokio::test]
    async fn the_release_list_request_carries_the_github_token() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/releases"))
            .and(header("authorization", "Bearer test-token"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!([])))
            .expect(1)
            .mount(&server)
            .await;
        let dir = tempfile::tempdir().unwrap();
        let mut updater = release_updater(dir.path(), &server, unsupervised);
        updater.github_token = || Box::pin(async { Some("test-token".to_string()) });

        let outcome = updater.self_update().await;

        assert_eq!(outcome, Ok(UpdateOutcome::AlreadyUpToDate));
    }

    #[tokio::test]
    async fn a_rejected_token_falls_back_to_an_anonymous_request() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(header("authorization", "Bearer expired"))
            .respond_with(ResponseTemplate::new(401))
            .up_to_n_times(1)
            .expect(1)
            .mount(&server)
            .await;
        serve_release(&server, &current_tag(), &expected_asset_name()).await;
        let dir = tempfile::tempdir().unwrap();
        let mut updater = release_updater(dir.path(), &server, unsupervised);
        updater.github_token = || Box::pin(async { Some("expired".to_string()) });

        let outcome = updater.self_update().await;

        assert_eq!(outcome, Ok(UpdateOutcome::AlreadyUpToDate));
    }

    #[tokio::test]
    async fn a_release_matching_the_running_version_is_already_up_to_date() {
        let server = MockServer::start().await;
        serve_release(&server, &current_tag(), &expected_asset_name()).await;
        let dir = tempfile::tempdir().unwrap();
        let updater = release_updater(dir.path(), &server, unsupervised);

        let outcome = updater.self_update().await;

        assert_eq!(outcome, Ok(UpdateOutcome::AlreadyUpToDate));
        assert_eq!(read(&updater.current), b"old binary");
    }

    #[tokio::test]
    async fn a_newer_release_replaces_the_binary_with_its_asset() {
        let server = MockServer::start().await;
        serve_release(&server, NEWER_TAG, &expected_asset_name()).await;
        serve_asset(
            &server,
            ResponseTemplate::new(200).set_body_bytes(b"new binary".to_vec()),
        )
        .await;
        let dir = tempfile::tempdir().unwrap();
        let updater = release_updater(dir.path(), &server, unsupervised);

        let outcome = updater.self_update().await;

        assert_eq!(outcome, Ok(UpdateOutcome::Applied));
        assert_eq!(read(&updater.current), b"new binary");
        assert!(!updater.current.with_extension("update-tmp").exists());
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&updater.current)
                .unwrap()
                .permissions()
                .mode();
            assert_eq!(mode & 0o777, 0o755);
        }
    }

    #[tokio::test]
    async fn a_newer_release_without_an_asset_for_this_platform_is_skipped() {
        let server = MockServer::start().await;
        serve_release(&server, NEWER_TAG, "llm-hub-plan9-mips").await;
        let dir = tempfile::tempdir().unwrap();
        let updater = release_updater(dir.path(), &server, unsupervised);

        let outcome = updater.self_update().await;

        assert_eq!(outcome, Ok(UpdateOutcome::AlreadyUpToDate));
        assert_eq!(read(&updater.current), b"old binary");
    }

    #[tokio::test]
    async fn a_failed_asset_download_is_an_error() {
        let server = MockServer::start().await;
        serve_release(&server, NEWER_TAG, &expected_asset_name()).await;
        serve_asset(&server, ResponseTemplate::new(404)).await;
        let dir = tempfile::tempdir().unwrap();
        let updater = release_updater(dir.path(), &server, unsupervised);

        let error = updater.self_update().await.unwrap_err();

        assert!(error.contains("404"), "{error}");
        assert_eq!(read(&updater.current), b"old binary");
    }

    fn running_parts() -> (u64, u64, u64) {
        let mut parts = release_version()
            .split('.')
            .map(|part| part.parse::<u64>().unwrap());
        (
            parts.next().unwrap(),
            parts.next().unwrap(),
            parts.next().unwrap(),
        )
    }

    /// Serves one release for the next patch, minor and major version, each with its own binary.
    async fn serve_level_releases(server: &MockServer) {
        let (major, minor, patch) = running_parts();
        let tags = [
            ("patch", format!("v{major}.{minor}.{}", patch + 5)),
            ("minor", format!("v{major}.{}.0", minor + 1)),
            ("major", format!("v{}.0.0", major + 1)),
        ];
        let releases: Vec<serde_json::Value> = tags
            .iter()
            .map(|(name, tag)| {
                json!({
                    "tag_name": tag,
                    "draft": false,
                    "assets": [{
                        "name": expected_asset_name(),
                        "browser_download_url": format!("{}/download/{name}", server.uri()),
                        "state": "uploaded", "size": name.len(),
                    }],
                })
            })
            .collect();
        serve_release_list(server, json!(releases)).await;
        for (name, _) in tags {
            Mock::given(method("GET"))
                .and(path(format!("/download/{name}")))
                .respond_with(ResponseTemplate::new(200).set_body_bytes(name.as_bytes().to_vec()))
                .mount(server)
                .await;
        }
    }

    fn level_updater(dir: &Path, server: &MockServer, level: UpdateLevel) -> Updater<FakeCommands> {
        let mut updater = updater(
            installed_binary(dir, b"old binary"),
            format!("{}/releases?per_page=100", server.uri()),
            FakeCommands::clean(),
            unsupervised,
        );
        updater.level = level;
        updater
    }

    #[tokio::test]
    async fn the_patch_and_minor_levels_install_the_newest_release_they_allow() {
        for (level, installed) in [(UpdateLevel::Patch, "patch"), (UpdateLevel::Minor, "minor")] {
            let server = MockServer::start().await;
            serve_level_releases(&server).await;
            let dir = tempfile::tempdir().unwrap();
            let updater = level_updater(dir.path(), &server, level);

            let outcome = updater.self_update().await;

            assert_eq!(outcome, Ok(UpdateOutcome::Applied), "{level:?}");
            assert_eq!(read(&updater.current), installed.as_bytes(), "{level:?}");
        }
    }

    #[tokio::test]
    async fn a_level_with_no_release_inside_it_keeps_the_running_version() {
        let (major, minor, _) = running_parts();
        let server = MockServer::start().await;
        serve_release_list(
            &server,
            json!([
                {"tag_name": format!("v{}.0.0", major + 1), "draft": false, "assets": []},
                {"tag_name": format!("v{major}.{}.0", minor + 1), "draft": false, "assets": []},
            ]),
        )
        .await;
        let dir = tempfile::tempdir().unwrap();
        let updater = level_updater(dir.path(), &server, UpdateLevel::Patch);

        let outcome = updater.self_update().await;

        assert_eq!(outcome, Ok(UpdateOutcome::AlreadyUpToDate));
        assert_eq!(read(&updater.current), b"old binary");
    }

    #[tokio::test]
    async fn a_draft_release_is_never_picked_by_a_level() {
        let (major, minor, patch) = running_parts();
        let server = MockServer::start().await;
        serve_release_list(
            &server,
            json!([{
                "tag_name": format!("v{major}.{minor}.{}", patch + 1),
                "draft": true,
                "assets": [],
            }]),
        )
        .await;
        let dir = tempfile::tempdir().unwrap();
        let updater = level_updater(dir.path(), &server, UpdateLevel::Minor);

        assert_eq!(
            updater.self_update().await,
            Ok(UpdateOutcome::AlreadyUpToDate)
        );
    }

    #[test]
    fn every_level_lists_releases() {
        for (level, url) in [
            (UpdateLevel::Major, "releases?per_page=100"),
            (UpdateLevel::Minor, "releases?per_page=100"),
            (UpdateLevel::Patch, "releases?per_page=100"),
        ] {
            let updater = Updater::system(PathBuf::from("/opt/llm-hub/llm-hub"), level);
            assert_eq!(
                updater.latest_release_url,
                format!("https://api.github.com/repos/{GITHUB_REPO}/{url}"),
                "{level:?}"
            );
        }
    }

    #[tokio::test]
    async fn a_failing_release_api_is_an_error() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/releases"))
            .respond_with(ResponseTemplate::new(500))
            .mount(&server)
            .await;
        let dir = tempfile::tempdir().unwrap();
        let updater = release_updater(dir.path(), &server, unsupervised);

        let error = updater.self_update().await.unwrap_err();

        assert!(error.contains("500"), "{error}");
    }

    #[tokio::test]
    async fn a_malformed_release_response_is_an_error() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/releases"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({"assets": []})))
            .mount(&server)
            .await;
        let dir = tempfile::tempdir().unwrap();
        let updater = release_updater(dir.path(), &server, unsupervised);

        let outcome = updater.self_update().await;

        assert!(outcome.is_err());
    }

    #[tokio::test]
    async fn an_auto_update_applies_a_newer_release_and_restarts_a_supervised_hub() {
        let server = MockServer::start().await;
        serve_release(&server, NEWER_TAG, &expected_asset_name()).await;
        serve_asset(
            &server,
            ResponseTemplate::new(200).set_body_bytes(b"new binary".to_vec()),
        )
        .await;
        let dir = tempfile::tempdir().unwrap();
        let updater = release_updater(dir.path(), &server, supervised);
        let notify = Notify::new();

        let report = updater.check_and_maybe_update(true, &notify).await;

        assert_eq!(report.kind, UpdateResultKind::Applied);
        assert_eq!(report.latest_version.as_deref(), Some("999.0.0"));
        assert_eq!(read(&updater.current), b"new binary");
        assert_eq!(report.last_install_path, Some(InstallPath::Handover));
        assert!(!restarted(&notify));
    }

    #[tokio::test]
    async fn a_failed_service_handover_is_not_reported_as_applied() {
        let server = MockServer::start().await;
        serve_release(&server, NEWER_TAG, &expected_asset_name()).await;
        serve_asset(
            &server,
            ResponseTemplate::new(200).set_body_bytes(b"new binary".to_vec()),
        )
        .await;
        let dir = tempfile::tempdir().unwrap();
        let mut updater = release_updater(dir.path(), &server, supervised);
        updater.handover = || Box::pin(async { Err("service disappeared".into()) });

        let report = updater.check_and_maybe_update(true, &Notify::new()).await;

        assert_eq!(report.kind, UpdateResultKind::Failed);
        assert!(report.message.contains("service handover failed"));
        assert_eq!(report.last_install_path, Some(InstallPath::Handover));
    }

    #[tokio::test]
    async fn an_unsupervised_hub_applies_the_auto_update_without_restarting() {
        let server = MockServer::start().await;
        serve_release(&server, NEWER_TAG, &expected_asset_name()).await;
        serve_asset(
            &server,
            ResponseTemplate::new(200).set_body_bytes(b"new binary".to_vec()),
        )
        .await;
        let dir = tempfile::tempdir().unwrap();
        let updater = release_updater(dir.path(), &server, unsupervised);
        let notify = Notify::new();

        let report = updater.check_and_maybe_update(true, &notify).await;

        assert_eq!(read(&updater.current), b"new binary");
        assert_eq!(report.last_install_path, Some(InstallPath::Swap));
        assert!(!restarted(&notify));
    }

    #[tokio::test]
    async fn with_auto_update_disabled_a_newer_release_is_only_reported() {
        let server = MockServer::start().await;
        serve_release(&server, NEWER_TAG, &expected_asset_name()).await;
        Mock::given(path("/download/asset"))
            .respond_with(ResponseTemplate::new(200))
            .expect(0)
            .mount(&server)
            .await;
        let dir = tempfile::tempdir().unwrap();
        let updater = release_updater(dir.path(), &server, supervised);
        let notify = Notify::new();

        let report = updater.check_and_maybe_update(false, &notify).await;

        assert_eq!(report.kind, UpdateResultKind::Available);
        assert_eq!(report.latest_version.as_deref(), Some("999.0.0"));
        assert_eq!(read(&updater.current), b"old binary");
        assert!(!restarted(&notify));
    }

    #[tokio::test]
    async fn newer_release_caches_changes_and_caps_the_list() {
        let server = MockServer::start().await;
        serve_release(&server, NEWER_TAG, &expected_asset_name()).await;
        let commits = (0..101)
            .map(|index| {
                json!({
                    "sha": format!("{index:040x}"),
                    "html_url": format!("https://example.test/commit/{index}"),
                    "commit": {"message": format!("Change {index}\n\nDetails")},
                    "author": {"login": format!("author-{index}")}
                })
            })
            .collect::<Vec<_>>();
        Mock::given(method("GET"))
            .and(path(format!(
                "/compare/v{}...{NEWER_TAG}",
                release_version()
            )))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "total_commits": 123,
                "commits": commits
            })))
            .mount(&server)
            .await;
        let dir = tempfile::tempdir().unwrap();
        let updater = release_updater(dir.path(), &server, unsupervised);

        let report = updater.check_and_maybe_update(false, &Notify::new()).await;

        assert_eq!(report.kind, UpdateResultKind::Available);
        assert_eq!(report.changes.len(), 100);
        assert_eq!(report.changes[0].subject, "Change 0");
        assert_eq!(report.changes_truncated, 23);
        assert!(report.compare_url.contains(NEWER_TAG));
    }

    #[tokio::test]
    async fn compare_failure_keeps_the_available_release_result() {
        let server = MockServer::start().await;
        serve_release(&server, NEWER_TAG, &expected_asset_name()).await;
        Mock::given(method("GET"))
            .and(path(format!(
                "/compare/v{}...{NEWER_TAG}",
                release_version()
            )))
            .respond_with(ResponseTemplate::new(503))
            .mount(&server)
            .await;
        let dir = tempfile::tempdir().unwrap();
        let updater = release_updater(dir.path(), &server, unsupervised);

        let report = updater.check_and_maybe_update(false, &Notify::new()).await;

        assert_eq!(report.kind, UpdateResultKind::Available);
        assert!(report.changes.is_empty());
        assert_eq!(report.changes_truncated, 0);
        assert!(report.compare_url.contains(NEWER_TAG));
    }

    #[tokio::test]
    async fn an_up_to_date_hub_skips_the_auto_update() {
        let server = MockServer::start().await;
        serve_release(&server, &current_tag(), &expected_asset_name()).await;
        let dir = tempfile::tempdir().unwrap();
        let updater = release_updater(dir.path(), &server, supervised);
        let notify = Notify::new();

        let report = updater.check_and_maybe_update(true, &notify).await;

        assert_eq!(report.kind, UpdateResultKind::UpToDate);
        assert_eq!(report.latest_version.as_deref(), Some(release_version()));
        assert_eq!(read(&updater.current), b"old binary");
        assert!(!restarted(&notify));
    }

    #[tokio::test]
    async fn update_comparison_is_capped_and_reports_truncation() {
        let server = MockServer::start().await;
        let updater = release_updater(tempfile::tempdir().unwrap().path(), &server, unsupervised);
        Mock::given(method("GET"))
            .and(path_regex(r"/compare/.*"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "total_commits": 103,
                "commits": (0..101).map(|index| json!({
                    "sha": format!("{index:07}abcdef"),
                    "html_url": format!("https://example.test/{index}"),
                    "commit": { "message": format!("commit {index}\n\nbody") },
                    "author": { "login": "octocat" }
                })).collect::<Vec<_>>()
            })))
            .mount(&server)
            .await;

        let info = updater.fetch_changes("v9.0.0").await;

        assert_eq!(info.changes.len(), MAX_CHANGES);
        assert_eq!(info.changes[0].subject, "commit 0");
        assert_eq!(info.changes[0].sha, "0000000");
        assert_eq!(info.changes_truncated, 3);
        assert!(info.compare_url.contains("compare/v"));
    }

    #[tokio::test]
    async fn a_failed_comparison_keeps_the_update_check_nonfatal() {
        let server = MockServer::start().await;
        let updater = release_updater(tempfile::tempdir().unwrap().path(), &server, unsupervised);
        Mock::given(method("GET"))
            .and(path_regex(r"/compare/.*"))
            .respond_with(ResponseTemplate::new(503))
            .mount(&server)
            .await;

        let info = updater.fetch_changes("v9.0.0").await;

        assert!(info.changes.is_empty());
        assert_eq!(info.changes_truncated, 0);
        assert!(info.compare_url.contains("compare/v"));
    }

    #[tokio::test]
    async fn a_failing_update_check_changes_nothing() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .respond_with(ResponseTemplate::new(503))
            .mount(&server)
            .await;
        let dir = tempfile::tempdir().unwrap();
        let updater = release_updater(dir.path(), &server, supervised);
        let notify = Notify::new();

        let report = updater.check_and_maybe_update(true, &notify).await;

        assert_eq!(report.kind, UpdateResultKind::Failed);
        assert_eq!(read(&updater.current), b"old binary");
        assert!(!restarted(&notify));
    }

    #[tokio::test]
    async fn a_failed_auto_update_does_not_restart() {
        let server = MockServer::start().await;
        serve_release(&server, NEWER_TAG, &expected_asset_name()).await;
        serve_asset(&server, ResponseTemplate::new(500)).await;
        let dir = tempfile::tempdir().unwrap();
        let updater = release_updater(dir.path(), &server, supervised);
        let notify = Notify::new();

        updater.check_and_maybe_update(true, &notify).await;

        assert_eq!(read(&updater.current), b"old binary");
        assert!(!restarted(&notify));
    }

    #[tokio::test]
    async fn a_release_pulled_between_check_and_update_does_not_restart() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/releases"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_json(json!([{"tag_name": NEWER_TAG, "assets": []}])),
            )
            .up_to_n_times(1)
            .with_priority(1)
            .mount(&server)
            .await;
        serve_release(&server, &current_tag(), &expected_asset_name()).await;
        let dir = tempfile::tempdir().unwrap();
        let updater = release_updater(dir.path(), &server, supervised);
        let notify = Notify::new();

        updater.check_and_maybe_update(true, &notify).await;

        assert_eq!(read(&updater.current), b"old binary");
        assert!(!restarted(&notify));
    }

    #[tokio::test]
    async fn a_source_install_updates_by_pulling_and_rebuilding() {
        let dir = tempfile::tempdir().unwrap();
        let repo = source_checkout(dir.path());
        let updater = source_updater(&repo, FakeCommands::clean(), unsupervised);

        let outcome = updater.self_update().await;

        assert_eq!(outcome, Ok(UpdateOutcome::Applied));
        assert_eq!(
            updater.commands.calls(),
            [
                "git pull --ff-only",
                "git rev-parse HEAD",
                "cargo build --release"
            ]
        );
        assert_eq!(read(&updater.current), b"fresh build");
        assert_eq!(installed_head(&repo).as_deref(), Some(HEAD));
    }

    #[tokio::test]
    async fn a_source_install_built_from_head_is_already_up_to_date() {
        let dir = tempfile::tempdir().unwrap();
        let repo = source_checkout(dir.path());
        std::fs::create_dir_all(repo.join("target")).unwrap();
        std::fs::write(installed_head_marker(&repo), format!("{HEAD}\n")).unwrap();
        let updater = source_updater(&repo, FakeCommands::clean(), unsupervised);

        let outcome = updater.self_update().await;

        assert_eq!(outcome, Ok(UpdateOutcome::AlreadyUpToDate));
        assert_eq!(
            updater.commands.calls(),
            ["git pull --ff-only", "git rev-parse HEAD"]
        );
        assert_eq!(read(&updater.current), b"old binary");
    }

    #[tokio::test]
    async fn a_failed_pull_stops_the_source_update() {
        let dir = tempfile::tempdir().unwrap();
        let repo = source_checkout(dir.path());
        let commands = FakeCommands {
            failing_program: Some("git"),
            ..FakeCommands::clean()
        };
        let updater = source_updater(&repo, commands, unsupervised);

        let error = updater.self_update().await.unwrap_err();

        assert_eq!(error, format!("git failed — {PULL_HINT}"));
        assert_eq!(updater.commands.calls(), ["git pull --ff-only"]);
    }

    #[tokio::test]
    async fn an_unreadable_head_stops_the_source_update() {
        let dir = tempfile::tempdir().unwrap();
        let repo = source_checkout(dir.path());
        let commands = FakeCommands {
            head: None,
            ..FakeCommands::clean()
        };
        let updater = source_updater(&repo, commands, unsupervised);

        let error = updater.self_update().await.unwrap_err();

        assert_eq!(error, "`git rev-parse HEAD` failed");
        assert_eq!(read(&updater.current), b"old binary");
    }

    #[tokio::test]
    async fn a_failed_build_keeps_the_installed_binary_and_retries_later() {
        let dir = tempfile::tempdir().unwrap();
        let repo = source_checkout(dir.path());
        let commands = FakeCommands {
            failing_program: Some("cargo"),
            ..FakeCommands::clean()
        };
        let updater = source_updater(&repo, commands, unsupervised);

        let error = updater.self_update().await.unwrap_err();

        assert_eq!(error, format!("cargo failed — {BUILD_HINT}"));
        assert_eq!(read(&updater.current), b"old binary");
        assert_eq!(installed_head(&repo), None);
    }

    #[tokio::test]
    async fn a_build_that_leaves_no_binary_is_an_error() {
        let dir = tempfile::tempdir().unwrap();
        let repo = source_checkout(dir.path());
        let commands = FakeCommands {
            build: None,
            ..FakeCommands::clean()
        };
        let updater = source_updater(&repo, commands, unsupervised);

        let error = updater.self_update().await.unwrap_err();

        assert!(error.starts_with("read fresh build "), "{error}");
        assert_eq!(read(&updater.current), b"old binary");
        assert_eq!(installed_head(&repo), None);
    }

    #[tokio::test]
    async fn a_hub_running_its_own_build_keeps_the_fresh_build_in_place() {
        let dir = tempfile::tempdir().unwrap();
        let repo = source_checkout(dir.path());
        let release = repo.join("target").join("release");
        std::fs::create_dir_all(&release).unwrap();
        let current = release.join(binary_name());
        std::fs::write(&current, b"old binary").unwrap();
        let updater = updater(current, String::new(), FakeCommands::clean(), unsupervised);

        let outcome = updater.self_update().await;

        assert_eq!(outcome, Ok(UpdateOutcome::Applied));
        assert_eq!(read(&updater.current), b"fresh build");
        assert!(!updater.current.with_extension("update-tmp").exists());
        assert_eq!(installed_head(&repo).as_deref(), Some(HEAD));
    }

    #[tokio::test]
    async fn with_auto_update_disabled_a_source_install_runs_no_commands() {
        let dir = tempfile::tempdir().unwrap();
        let repo = source_checkout(dir.path());
        let updater = source_updater(&repo, FakeCommands::clean(), supervised);
        let notify = Notify::new();

        updater.check_and_maybe_update(false, &notify).await;

        assert!(updater.commands.calls().is_empty());
        assert!(!restarted(&notify));
    }

    #[tokio::test]
    async fn a_dirty_checkout_is_not_auto_updated() {
        let dir = tempfile::tempdir().unwrap();
        let repo = source_checkout(dir.path());
        let commands = FakeCommands {
            status: Some(" M src/main.rs\n"),
            ..FakeCommands::clean()
        };
        let updater = source_updater(&repo, commands, supervised);
        let notify = Notify::new();

        let report = updater.check_and_maybe_update(true, &notify).await;

        assert_eq!(report.kind, UpdateResultKind::Skipped);
        assert_eq!(updater.commands.calls(), ["git status --porcelain"]);
        assert!(!restarted(&notify));
    }

    #[tokio::test]
    async fn an_unreadable_worktree_status_skips_the_source_auto_update() {
        let dir = tempfile::tempdir().unwrap();
        let repo = source_checkout(dir.path());
        let commands = FakeCommands {
            status: None,
            ..FakeCommands::clean()
        };
        let updater = source_updater(&repo, commands, supervised);
        let notify = Notify::new();

        updater.check_and_maybe_update(true, &notify).await;

        assert_eq!(updater.commands.calls(), ["git status --porcelain"]);
        assert!(!restarted(&notify));
    }

    #[tokio::test]
    async fn a_clean_checkout_auto_updates_with_handover() {
        let dir = tempfile::tempdir().unwrap();
        let repo = source_checkout(dir.path());
        let updater = source_updater(&repo, FakeCommands::clean(), supervised);
        let notify = Notify::new();

        let report = updater.check_and_maybe_update(true, &notify).await;

        assert_eq!(read(&updater.current), b"fresh build");
        assert_eq!(report.last_install_path, Some(InstallPath::Handover));
        assert!(!restarted(&notify));
    }

    #[tokio::test]
    async fn a_failed_source_auto_update_does_not_restart() {
        let dir = tempfile::tempdir().unwrap();
        let repo = source_checkout(dir.path());
        let commands = FakeCommands {
            failing_program: Some("cargo"),
            ..FakeCommands::clean()
        };
        let updater = source_updater(&repo, commands, supervised);
        let notify = Notify::new();

        updater.check_and_maybe_update(true, &notify).await;

        assert_eq!(read(&updater.current), b"old binary");
        assert!(!restarted(&notify));
    }

    #[tokio::test]
    async fn an_up_to_date_source_checkout_does_not_restart() {
        let dir = tempfile::tempdir().unwrap();
        let repo = source_checkout(dir.path());
        std::fs::create_dir_all(repo.join("target")).unwrap();
        std::fs::write(installed_head_marker(&repo), HEAD).unwrap();
        let updater = source_updater(&repo, FakeCommands::clean(), supervised);
        let notify = Notify::new();

        updater.check_and_maybe_update(true, &notify).await;

        assert!(
            !updater
                .commands
                .calls()
                .contains(&"cargo build --release".to_string())
        );
        assert!(!restarted(&notify));
    }

    #[test]
    fn the_system_updater_reads_the_latest_github_release() {
        let updater = Updater::system(PathBuf::from("/opt/llm-hub/llm-hub"), UpdateLevel::Major);

        assert_eq!(
            updater.latest_release_url,
            format!("https://api.github.com/repos/{GITHUB_REPO}/releases?per_page=100")
        );
        assert_eq!(updater.current, PathBuf::from("/opt/llm-hub/llm-hub"));
    }

    fn rel(tag: &str, assets: &[&str]) -> Release {
        Release {
            tag_name: tag.to_string(),
            draft: false,
            prerelease: false,
            assets: assets
                .iter()
                .map(|name| Asset {
                    name: (*name).to_string(),
                    browser_download_url: String::new(),
                    state: Some("uploaded".to_string()),
                    size: Some(1),
                })
                .collect(),
        }
    }

    fn pick(level: UpdateLevel, releases: Vec<Release>, asset: &str) -> Option<String> {
        select_release(level, "1.2.3", releases, asset).map(|r| r.tag_name)
    }

    #[test]
    fn asset_names_cover_every_supported_platform() {
        for (os, arch, suffix, name) in [
            ("macos", "aarch64", "", "llm-hub-macos-aarch64"),
            ("macos", "x86_64", "", "llm-hub-macos-x86_64"),
            ("windows", "x86_64", ".exe", "llm-hub-windows-x86_64.exe"),
            ("linux", "x86_64", "", "llm-hub-linux-x86_64"),
        ] {
            assert_eq!(asset_name_for(os, arch, suffix), name);
        }
    }

    #[test]
    fn each_platform_picks_the_highest_release_with_its_own_asset() {
        for asset in [
            "llm-hub-macos-aarch64",
            "llm-hub-macos-x86_64",
            "llm-hub-windows-x86_64.exe",
            "llm-hub-linux-x86_64",
        ] {
            let releases = vec![
                rel("v1.5.0", &["other-asset"]),
                rel("v1.4.0", &[asset]),
                rel("v1.3.0", &["llm-hub-macos-aarch64", "llm-hub-macos-x86_64"]),
            ];
            let want = Some("v1.4.0".to_string());
            for level in [UpdateLevel::Major, UpdateLevel::Minor] {
                assert_eq!(
                    pick(level, releases_clone(&releases), asset),
                    want,
                    "{asset}"
                );
            }
        }
    }

    fn releases_clone(releases: &[Release]) -> Vec<Release> {
        releases
            .iter()
            .map(|r| {
                rel(
                    &r.tag_name,
                    &r.assets.iter().map(|a| a.name.as_str()).collect::<Vec<_>>(),
                )
            })
            .collect()
    }

    #[test]
    fn selection_is_independent_of_release_order() {
        let asset = "a";
        let releases = vec![
            rel("v1.2.9", &[asset]),
            rel("v2.0.0", &[asset]),
            rel("v1.2.4", &[asset]),
        ];
        assert_eq!(
            pick(UpdateLevel::Major, releases, asset),
            Some("v2.0.0".into())
        );
        let releases = vec![
            rel("v1.2.9", &[asset]),
            rel("v2.0.0", &[asset]),
            rel("v1.2.4", &[asset]),
        ];
        assert_eq!(
            pick(UpdateLevel::Patch, releases, asset),
            Some("v1.2.9".into())
        );
    }

    #[test]
    fn a_newer_release_missing_the_asset_is_skipped_and_never_downgraded() {
        let releases = vec![
            rel("v3.0.0", &[]),
            rel("v1.1.0", &["a"]),
            rel("v1.2.3", &[]),
        ];
        // Only the running version is left: it needs no asset and stays selected.
        assert_eq!(
            pick(UpdateLevel::Major, releases, "a"),
            Some("v1.2.3".into())
        );
        let releases = vec![rel("v3.0.0", &[])];
        assert_eq!(pick(UpdateLevel::Major, releases, "a"), None);
    }

    #[test]
    fn drafts_prereleases_and_incomplete_assets_are_not_eligible() {
        let mut draft = rel("v2.0.0", &["a"]);
        draft.draft = true;
        let mut pre = rel("v2.1.0", &["a"]);
        pre.prerelease = true;
        let mut partial = rel("v2.2.0", &["a"]);
        partial.assets[0].state = Some("starter".into());
        let ok = rel("v1.9.0", &["a"]);
        assert_eq!(
            pick(UpdateLevel::Major, vec![draft, pre, partial, ok], "a"),
            Some("v1.9.0".into())
        );
    }

    #[test]
    fn version_policies_bound_the_selection() {
        let mk = || {
            vec![
                rel("v2.0.0", &["a"]),
                rel("v1.9.0", &["a"]),
                rel("v1.2.8", &["a"]),
            ]
        };
        assert_eq!(pick(UpdateLevel::Major, mk(), "a"), Some("v2.0.0".into()));
        assert_eq!(pick(UpdateLevel::Minor, mk(), "a"), Some("v1.9.0".into()));
        assert_eq!(pick(UpdateLevel::Patch, mk(), "a"), Some("v1.2.8".into()));
    }

    #[tokio::test]
    async fn major_check_and_install_agree_on_the_highest_installable_release() {
        let (major, _, _) = running_parts();
        let server = MockServer::start().await;
        serve_release_list(
            &server,
            json!([
                {"tag_name": format!("v{}.0.0", major + 2), "assets": []},
                {"tag_name": format!("v{}.0.0", major + 1), "assets": [{
                    "name": expected_asset_name(),
                    "browser_download_url": format!("{}/download/asset", server.uri()),
                    "state": "uploaded", "size": 3,
                    "state": "uploaded", "size": 3,
                }]},
            ]),
        )
        .await;
        serve_asset(
            &server,
            ResponseTemplate::new(200).set_body_bytes(b"new".to_vec()),
        )
        .await;
        let dir = tempfile::tempdir().unwrap();
        let updater = release_updater(dir.path(), &server, unsupervised);
        let notify = Notify::new();

        let report = updater.check_and_maybe_update(false, &notify).await;
        assert_eq!(report.latest_version, Some(format!("{}.0.0", major + 1)));
        assert_eq!(updater.self_update().await, Ok(UpdateOutcome::Applied));
        assert_eq!(read(&updater.current), b"new");
    }

    #[tokio::test]
    async fn a_truncated_download_is_not_installed() {
        let server = MockServer::start().await;
        serve_release_list(
            &server,
            json!([{"tag_name": NEWER_TAG, "assets": [{
                "name": expected_asset_name(),
                "browser_download_url": format!("{}/download/asset", server.uri()),
                "state": "uploaded",
                "size": 10,
            }]}]),
        )
        .await;
        serve_asset(
            &server,
            ResponseTemplate::new(200).set_body_bytes(b"abc".to_vec()),
        )
        .await;
        let dir = tempfile::tempdir().unwrap();
        let updater = release_updater(dir.path(), &server, unsupervised);

        assert!(
            updater
                .self_update()
                .await
                .unwrap_err()
                .contains("incomplete")
        );
        assert_eq!(read(&updater.current), b"old binary");
    }

    #[tokio::test]
    async fn an_empty_download_is_not_installed() {
        let server = MockServer::start().await;
        serve_release_list(
            &server,
            json!([{"tag_name": NEWER_TAG, "assets": [{
                "name": expected_asset_name(), "state": "uploaded", "size": 5,
                "browser_download_url": format!("{}/download/asset", server.uri()),
            }]}]),
        )
        .await;
        serve_asset(&server, ResponseTemplate::new(200)).await;
        let dir = tempfile::tempdir().unwrap();
        let updater = release_updater(dir.path(), &server, unsupervised);

        let error = updater.self_update().await.unwrap_err();

        assert!(error.contains("empty"), "{error}");
        assert_eq!(read(&updater.current), b"old binary");
    }

    #[test]
    fn only_uploaded_assets_with_positive_size_are_eligible() {
        let asset = |state: Option<&str>, size: Option<u64>| Asset {
            name: "a".into(),
            browser_download_url: String::new(),
            state: state.map(str::to_string),
            size,
        };
        assert!(asset(Some("uploaded"), Some(1)).is_complete());
        assert!(!asset(Some("uploaded"), Some(0)).is_complete());
        assert!(!asset(Some("uploaded"), None).is_complete());
        assert!(!asset(Some("starter"), Some(1)).is_complete());
        assert!(!asset(None, Some(1)).is_complete());
    }

    #[test]
    fn exact_arch_fallback_skips_empty_and_zero_byte_assets() {
        let exact = expected_asset_name();
        let make = |tag: &str, state: &str, size: u64| Release {
            tag_name: tag.into(),
            draft: false,
            prerelease: false,
            assets: vec![Asset {
                name: exact.clone(),
                browser_download_url: String::new(),
                state: Some(state.into()),
                size: Some(size),
            }],
        };
        let mut empty_latest = make("v9.0.0", "uploaded", 1);
        empty_latest.assets.clear();
        let releases = vec![
            empty_latest,
            make("v8.0.0", "uploaded", 0),
            make("v7.0.0", "starter", 5),
            make("v6.0.0", "uploaded", 5),
        ];
        assert_eq!(
            pick(UpdateLevel::Major, releases, &exact).as_deref(),
            Some("v6.0.0")
        );
    }

    #[tokio::test]
    async fn release_listing_follows_next_page_on_the_same_origin_only() {
        let server = MockServer::start().await;
        let next = format!("<{}/page2>; rel=\"next\"", server.uri());
        Mock::given(method("GET"))
            .and(path("/releases"))
            .respond_with(
                ResponseTemplate::new(200)
                    .insert_header("link", next.as_str())
                    .set_body_json(json!([{"tag_name": NEWER_TAG, "assets": []}])),
            )
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/page2"))
            .respond_with(
                ResponseTemplate::new(200)
                    .insert_header("link", "<http://evil.invalid/x>; rel=\"next\"")
                    .set_body_json(json!([{"tag_name": NEWER_TAG, "assets": [{
                        "name": expected_asset_name(), "state": "uploaded", "size": 3,
                        "browser_download_url": "http://x/y",
                    }]}])),
            )
            .mount(&server)
            .await;
        let dir = tempfile::tempdir().unwrap();
        let updater = release_updater(dir.path(), &server, unsupervised);

        let release = updater.fetch_latest().await.unwrap();

        assert_eq!(release.map(|r| r.tag_name), Some(NEWER_TAG.to_string()));
        let origin = reqwest::Url::parse("http://a.test/r").unwrap();
        let mut headers = reqwest::header::HeaderMap::new();
        headers.insert(
            reqwest::header::LINK,
            "<http://evil.invalid/x>; rel=\"next\"".parse().unwrap(),
        );
        assert!(next_page(&headers, &origin).is_none());
    }

    #[tokio::test]
    async fn release_listing_keeps_the_best_candidate_across_out_of_order_pages() {
        let asset = |tag: &str| {
            json!({"tag_name": tag, "assets": [{
                "name": expected_asset_name(), "state": "uploaded", "size": 3,
                "browser_download_url": "http://x/y",
            }]})
        };
        let running = format!("v{}", release_version());
        let server = MockServer::start().await;
        let next = format!("<{}/page2>; rel=\"next\"", server.uri());
        Mock::given(method("GET"))
            .and(path("/releases"))
            .respond_with(
                ResponseTemplate::new(200)
                    .insert_header("link", next.as_str())
                    .set_body_json(json!([{"tag_name": "v900.0.0", "assets": []}, asset(&running), asset("v900.1.0")])),
            )
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/page2"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!([asset("v900.2.0")])))
            .mount(&server)
            .await;
        let dir = tempfile::tempdir().unwrap();
        let updater = release_updater(dir.path(), &server, unsupervised);

        let release = updater.fetch_latest().await.unwrap();

        assert_eq!(release.map(|r| r.tag_name), Some("v900.2.0".to_string()));
    }

    #[tokio::test]
    async fn release_listing_keeps_the_running_version_over_an_empty_page() {
        let running = format!("v{}", release_version());
        let server = MockServer::start().await;
        let next = format!("<{}/page2>; rel=\"next\"", server.uri());
        Mock::given(method("GET"))
            .and(path("/releases"))
            .respond_with(
                ResponseTemplate::new(200)
                    .insert_header("link", next.as_str())
                    .set_body_json(json!([{"tag_name": running, "assets": []}])),
            )
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/page2"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!([])))
            .mount(&server)
            .await;
        let dir = tempfile::tempdir().unwrap();
        let updater = release_updater(dir.path(), &server, unsupervised);

        let release = updater.fetch_latest().await.unwrap();

        assert_eq!(release.map(|r| r.tag_name), Some(running));
    }

    #[tokio::test]
    async fn release_listing_scans_later_pages_when_the_first_row_is_eligible() {
        let server = MockServer::start().await;
        let next = format!("<{}/page2>; rel=\"next\"", server.uri());
        Mock::given(method("GET"))
            .and(path("/releases"))
            .respond_with(
                ResponseTemplate::new(200)
                    .insert_header("link", next.as_str())
                    .set_body_json(json!([{"tag_name": "v900.0.0", "assets": [{
                        "name": expected_asset_name(), "state": "uploaded", "size": 3,
                        "browser_download_url": "http://x/y",
                    }]}])),
            )
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/page2"))
            .respond_with(ResponseTemplate::new(200).set_body_json(
                json!([{"tag_name": "v900.1.0", "assets": [{
                    "name": expected_asset_name(), "state": "uploaded", "size": 3,
                    "browser_download_url": "http://x/y",
                }]}]),
            ))
            .mount(&server)
            .await;
        let dir = tempfile::tempdir().unwrap();
        let updater = release_updater(dir.path(), &server, unsupervised);

        let release = updater.fetch_latest().await.unwrap();

        assert_eq!(release.map(|r| r.tag_name), Some("v900.1.0".to_string()));
    }

    #[test]
    fn a_release_tag_drops_its_v_prefix_for_version_comparison() {
        assert_eq!(release_version_tag("v1.2.3"), "1.2.3");
    }

    #[test]
    fn the_release_version_drops_local_build_metadata() {
        let version = release_version();

        assert!(!version.contains('+'));
        assert!(VERSION.starts_with(version));
    }

    #[test]
    fn the_release_asset_is_named_after_this_platform() {
        let name = expected_asset_name();

        assert!(name.starts_with(&format!(
            "llm-hub-{}-{}",
            std::env::consts::OS,
            std::env::consts::ARCH
        )));
    }

    #[test]
    fn recording_the_installed_head_without_a_target_dir_is_skipped() {
        let dir = tempfile::tempdir().unwrap();

        record_installed_head(dir.path(), HEAD);

        assert_eq!(installed_head(dir.path()), None);
    }

    #[test]
    fn only_the_same_existing_file_counts_as_the_same_file() {
        let dir = tempfile::tempdir().unwrap();
        let a = dir.path().join("a");
        let b = dir.path().join("b");
        std::fs::write(&a, b"a").unwrap();
        std::fs::write(&b, b"b").unwrap();

        assert!(is_same_file(&a, &dir.path().join(".").join("a")));
        assert!(!is_same_file(&a, &b));
        assert!(!is_same_file(&a, &dir.path().join("missing")));
    }

    #[test]
    fn replacing_a_binary_in_a_missing_directory_fails() {
        let dir = tempfile::tempdir().unwrap();
        let current = dir.path().join("missing").join(binary_name());

        let error = replace_binary(&current, b"new binary").unwrap_err();

        assert!(error.starts_with("write update failed: "), "{error}");
    }

    #[test]
    fn a_set_aside_binary_is_restored_when_nothing_replaced_it() {
        let dir = tempfile::tempdir().unwrap();
        let original = dir.path().join("llm-hub");
        let aside = dir.path().join("llm-hub.old");
        std::fs::write(&aside, b"old binary").unwrap();

        restore_set_aside(Some(&aside), &original);

        assert_eq!(read(&original), b"old binary");
        assert!(!aside.exists());
    }

    #[test]
    fn a_set_aside_binary_stays_aside_when_a_new_one_took_its_place() {
        let dir = tempfile::tempdir().unwrap();
        let original = dir.path().join("llm-hub");
        let aside = dir.path().join("llm-hub.old");
        std::fs::write(&original, b"new binary").unwrap();
        std::fs::write(&aside, b"old binary").unwrap();

        restore_set_aside(Some(&aside), &original);

        assert_eq!(read(&original), b"new binary");
        assert_eq!(read(&aside), b"old binary");
    }

    #[test]
    fn a_missing_set_aside_binary_leaves_the_path_empty() {
        let dir = tempfile::tempdir().unwrap();
        let original = dir.path().join("llm-hub");

        restore_set_aside(Some(&dir.path().join("llm-hub.old")), &original);
        restore_set_aside(None, &original);

        assert!(!original.exists());
    }

    #[tokio::test]
    async fn system_commands_run_and_read_git_in_the_checkout() {
        let dir = tempfile::tempdir().unwrap();

        SystemCommands
            .run(dir.path(), "git", &["init", "--quiet"], PULL_HINT)
            .await
            .unwrap();
        let clean = SystemCommands
            .capture_git(dir.path(), &["status", "--porcelain"])
            .await;
        std::fs::write(dir.path().join("new-file"), b"x").unwrap();
        let dirty = SystemCommands
            .capture_git(dir.path(), &["status", "--porcelain"])
            .await;

        assert_eq!(clean, Ok(String::new()));
        assert_eq!(dirty, Ok("?? new-file\n".to_string()));
    }

    #[tokio::test]
    async fn a_failing_git_read_reports_the_command_and_checkout() {
        let dir = tempfile::tempdir().unwrap();

        let error = SystemCommands
            .capture_git(
                dir.path(),
                &["rev-parse", "--verify", "llm-hub-missing-ref"],
            )
            .await
            .unwrap_err();

        assert!(
            error.starts_with("`git rev-parse --verify llm-hub-missing-ref` failed ("),
            "{error}"
        );
        assert!(
            error.ends_with(&format!("in {}", dir.path().display())),
            "{error}"
        );
    }

    #[tokio::test]
    async fn a_failing_command_reports_the_hint() {
        let dir = tempfile::tempdir().unwrap();

        let error = SystemCommands
            .run(
                dir.path(),
                "git",
                &["rev-parse", "--verify", "--quiet", "llm-hub-missing-ref"],
                BUILD_HINT,
            )
            .await
            .unwrap_err();

        assert!(
            error.starts_with("`git rev-parse --verify --quiet llm-hub-missing-ref` failed ("),
            "{error}"
        );
        assert!(error.ends_with(BUILD_HINT), "{error}");
    }

    #[tokio::test]
    async fn a_missing_program_is_reported_as_not_found() {
        let dir = tempfile::tempdir().unwrap();

        let error = SystemCommands
            .run(dir.path(), "llm-hub-missing-tool", &[], BUILD_HINT)
            .await
            .unwrap_err();

        assert_eq!(
            error,
            "llm-hub-missing-tool not found on PATH — required to update a source install"
        );
    }
}
