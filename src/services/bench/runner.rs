use std::collections::BTreeSet;
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};

use super::keep_list::parse_keep_list;
use super::limits::Limits;
use super::report::{write_json_report, write_markdown_report};
use super::retry::{self, RequestFailure};
use super::{BenchRecord, BenchStatus, BenchSuite};
use crate::services::launch::harness::Harness;
use crate::services::launch::hub_client::HubClient;
use crate::services::launch::hub_endpoint::HubEndpoint;

const RESULTS_FILE: &str = "results.json";
const REPORT_FILE: &str = "report.md";
const LOCKS_DIR: &str = ".locks";
const WARMUP_TIMEOUT: std::time::Duration = std::time::Duration::from_mins(5);

/// Defines one local benchmark invocation.
#[derive(Debug)]
pub(super) struct RunOptions {
    pub(super) keep_list: PathBuf,
    pub(super) suites: Vec<BenchSuite>,
    pub(super) model: Option<String>,
    pub(super) harnesses: Vec<Harness>,
    pub(super) out_dir: PathBuf,
    pub(super) limits: Limits,
    pub(super) resume: bool,
}

pub(super) async fn run(options: RunOptions) -> Result<(), String> {
    fs::create_dir_all(&options.out_dir)
        .map_err(|error| output_error("create output directory", &error))?;
    fs::create_dir_all(options.out_dir.join(LOCKS_DIR))
        .map_err(|error| output_error("create lock directory", &error))?;

    let endpoint = HubEndpoint::from_lookup(|name| std::env::var(name).ok());
    let client = HubClient::new(endpoint.clone()).map_err(|error| error.clone())?;
    client.check_reachable().await?;
    let catalog = client.models().await;
    let available: BTreeSet<&str> = catalog
        .iter()
        .map(crate::schemas::launch::hub_model::HubModel::id)
        .collect();
    let mut models = parse_keep_list(&options.keep_list).map_err(|error| error.to_string())?;
    if let Some(model) = options.model.as_deref() {
        models.retain(|candidate| candidate == model);
    }
    if models.is_empty() {
        return Err("keep list contains no selected model".to_owned());
    }
    for model in &models {
        if !model.starts_with("local/") || !available.contains(model.as_str()) {
            return Err(format!("model is not a local hub row: {model}"));
        }
    }

    let results_path = options.out_dir.join(RESULTS_FILE);
    let mut records = load_records(&results_path, options.resume)?;
    let mut completed = completed_keys(&records);
    let http = crate::services::http_client::builder()
        .build()
        .map_err(|error| format!("benchmark client could not be built: {error}"))?;

    for model in models {
        let _lock = RowLock::acquire(&options.out_dir, &model)?;
        warm_up(
            &http,
            &endpoint,
            &model,
            options.limits.request_timeout.max(WARMUP_TIMEOUT),
            options.limits.retry_backoff,
        )
        .await?;
        for suite in &options.suites {
            if resume_suite_complete(
                &completed,
                &model,
                *suite,
                expected_record_count(*suite, options.harnesses.len()),
            ) {
                continue;
            }
            let produced = run_suite(
                &http,
                &endpoint,
                &model,
                *suite,
                &options.harnesses,
                options.limits,
            )
            .await;
            for record in produced {
                let key = record_key(&record);
                if completed.contains(&key) {
                    continue;
                }
                if matches!(
                    record.status,
                    BenchStatus::Pass | BenchStatus::Fail | BenchStatus::Skipped
                ) {
                    completed.insert(key.clone());
                }
                if let Some(previous) = records
                    .iter_mut()
                    .find(|existing| record_key(existing) == key)
                {
                    *previous = record;
                } else {
                    records.push(record);
                }
            }
            write_json_report(&results_path, &records).map_err(|error| error.to_string())?;
        }
    }

    write_json_report(&results_path, &records).map_err(|error| error.to_string())?;
    write_markdown_report(&options.out_dir.join(REPORT_FILE), &records)
        .map_err(|error| error.to_string())
}

async fn warm_up(
    http: &reqwest::Client,
    endpoint: &HubEndpoint,
    model: &str,
    timeout: std::time::Duration,
    retry_backoff: std::time::Duration,
) -> Result<(), String> {
    let body = serde_json::json!({
        "model": model,
        "messages": [{"role": "user", "content": "Reply with OK."}],
        "max_tokens": 1,
        "stream": false
    });
    retry::send(
        || async {
            http.post(format!("{}/v1/chat/completions", endpoint.url()))
                .bearer_auth(endpoint.api_key())
                .timeout(timeout)
                .json(&body)
                .send()
                .await
                .map_err(|error| RequestFailure::from_reqwest(&error))?
                .error_for_status()
                .map_err(|error| RequestFailure::from_reqwest(&error))?;
            Ok(())
        },
        retry_backoff,
    )
    .await
    .map_err(|error| format!("warm-up failed for {model}: {error}"))
}

async fn run_suite(
    http: &reqwest::Client,
    endpoint: &HubEndpoint,
    model: &str,
    suite: BenchSuite,
    harnesses: &[Harness],
    limits: Limits,
) -> Vec<BenchRecord> {
    match suite {
        BenchSuite::Speed => super::speed::run(model, endpoint, limits).await,
        BenchSuite::Checks => super::checks::run(http, endpoint, model, limits).await,
        BenchSuite::Generic => match super::generic::run(model, endpoint, limits).await {
            Ok(records) => records,
            Err(detail) => vec![suite_error(model, suite, detail)],
        },
        BenchSuite::Harness => {
            let mut records = Vec::with_capacity(harnesses.len());
            for harness in harnesses {
                records.push(super::harness_run::run_harness(model, *harness, limits).await);
            }
            records
        }
    }
}

fn load_records(path: &Path, resume: bool) -> Result<Vec<BenchRecord>, String> {
    if !resume || !path.exists() {
        return Ok(Vec::new());
    }
    let body =
        fs::read_to_string(path).map_err(|error| output_error("read prior results", &error))?;
    serde_json::from_str(&body).map_err(|error| format!("prior results are invalid: {error}"))
}

fn completed_keys(records: &[BenchRecord]) -> BTreeSet<String> {
    records
        .iter()
        .filter(|record| {
            matches!(
                record.status,
                BenchStatus::Pass | BenchStatus::Fail | BenchStatus::Skipped
            )
        })
        .map(record_key)
        .collect()
}

fn resume_suite_complete(
    completed: &BTreeSet<String>,
    model: &str,
    suite: BenchSuite,
    expected_count: usize,
) -> bool {
    let prefix = format!("{model}\0{suite}\0");
    completed
        .iter()
        .filter(|key| key.starts_with(&prefix))
        .count()
        >= expected_count
}

const fn expected_record_count(suite: BenchSuite, harness_count: usize) -> usize {
    match suite {
        BenchSuite::Checks => 2,
        BenchSuite::Speed | BenchSuite::Generic => 4,
        BenchSuite::Harness => harness_count,
    }
}

fn record_key(record: &BenchRecord) -> String {
    format!("{}\0{}\0{}", record.model, record.suite, record.case)
}

fn suite_error(model: &str, suite: BenchSuite, detail: String) -> BenchRecord {
    BenchRecord {
        schema: 1,
        model: model.to_owned(),
        suite,
        case: "suite".to_owned(),
        status: BenchStatus::Error,
        metrics: serde_json::json!({}),
        started_at: String::new(),
        wall_s: 0.0,
        detail,
    }
}

fn output_error(action: &str, error: &std::io::Error) -> String {
    format!("could not {action}: {error}")
}

struct RowLock {
    path: PathBuf,
}

impl RowLock {
    fn acquire(out_dir: &Path, model: &str) -> Result<Self, String> {
        let name = model.replace(['/', '\\'], "_");
        let path = out_dir.join(LOCKS_DIR).join(format!("{name}.lock"));
        let mut file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&path)
            .map_err(|error| {
                if error.kind() == std::io::ErrorKind::AlreadyExists {
                    format!("benchmark lock already exists for {model}")
                } else {
                    output_error("create model lock", &error)
                }
            })?;
        writeln!(file, "{}", std::process::id())
            .map_err(|error| output_error("write model lock", &error))?;
        Ok(Self { path })
    }
}

impl Drop for RowLock {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.path);
    }
}

#[cfg(test)]
mod tests {
    use std::fs;

    use super::{RowLock, completed_keys, load_records, record_key, resume_suite_complete};
    use crate::services::bench::{BenchRecord, BenchStatus, BenchSuite};

    #[test]
    fn model_lock_is_exclusive_and_removed_on_drop() {
        let dir = tempfile::tempdir().unwrap();
        fs::create_dir(dir.path().join(".locks")).unwrap();
        let lock = RowLock::acquire(dir.path(), "local/m").unwrap();

        assert!(RowLock::acquire(dir.path(), "local/m").is_err());
        let path = lock.path.clone();
        drop(lock);
        assert!(!path.exists());
    }

    #[test]
    fn completed_records_exclude_retryable_statuses() {
        let pass = record(BenchStatus::Pass, "one");
        let failed = record(BenchStatus::Timeout, "two");
        let completed = completed_keys(&[pass.clone(), failed]);

        assert!(completed.contains(&record_key(&pass)));
        assert_eq!(completed.len(), 1);
    }

    #[test]
    fn resume_completion_counts_only_the_selected_suite_and_model() {
        let records = [
            record(BenchStatus::Pass, "one"),
            record(BenchStatus::Pass, "two"),
            record_for("local/big", BenchSuite::Checks, BenchStatus::Pass, "one"),
            record_for("local/m", BenchSuite::Speed, BenchStatus::Pass, "prompt-1k"),
        ];
        let completed = completed_keys(&records);

        assert!(resume_suite_complete(
            &completed,
            "local/m",
            BenchSuite::Checks,
            2
        ));
        assert!(!resume_suite_complete(
            &completed,
            "local/m",
            BenchSuite::Speed,
            4
        ));
    }

    #[test]
    fn resume_loads_existing_records_and_new_runs_start_empty() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("results.json");
        let body = serde_json::to_string(&[record(BenchStatus::Pass, "one")]).unwrap();
        fs::write(&path, body).unwrap();

        assert_eq!(load_records(&path, true).unwrap().len(), 1);
        assert!(load_records(&path, false).unwrap().is_empty());
    }

    fn record(status: BenchStatus, case: &str) -> BenchRecord {
        record_for("local/m", BenchSuite::Checks, status, case)
    }

    fn record_for(model: &str, suite: BenchSuite, status: BenchStatus, case: &str) -> BenchRecord {
        BenchRecord {
            schema: 1,
            model: model.into(),
            suite,
            case: case.into(),
            status,
            metrics: serde_json::json!({}),
            started_at: String::new(),
            wall_s: 0.0,
            detail: String::new(),
        }
    }
}
