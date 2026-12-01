//! Runs the staged local model gate for one profile, model and engine.

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use reqwest::StatusCode;
use serde_json::{Value, json};
use tokio::process::Child;

use super::{
    FingerprintEngine, GateLimits, GateOutcome, GateReason, GateStage, GateVerdict, OutputShape,
    StderrClass, check_output_shape, classify_stderr, fingerprint, is_contention,
};
use crate::configs::LocalServingConfig;
use crate::services::local_serving::command::build_argv;
use crate::services::local_serving::gate_file::{GateRecord, append_record};
use crate::services::local_serving::memory::{budget_gb, estimate_gb, total_ram_bytes};
use crate::services::local_serving::pool::{GateSlot, LocalPool};
use crate::services::local_serving::registry_rows::{Engine, RegistryRow, resolve_model_file};
use crate::services::managed_process::{NotReady, spawn_logged, terminate, wait_ready};
use crate::services::sse::{SseFrames, parse_data_frame};

const GATE_VERSION: u64 = 1;
const IMPLEMENTATION: &str = "llm-hub";
const POLL_INTERVAL: Duration = Duration::from_millis(250);
const LOOPBACK: &str = "127.0.0.1";
const STDERR_TAIL_BYTES: usize = 4_000;

/// Runs one local model gate attempt and writes its result to the profile gate file.
pub(crate) async fn run(
    pool: &LocalPool,
    profile: &str,
    model: &str,
    engine: Engine,
    config: &LocalServingConfig,
) -> GateRecord {
    let record = run_with_limits(
        pool,
        profile,
        model,
        engine,
        config,
        GateLimits::production(),
    )
    .await;
    record.and_append(&config.gate_file)
}

#[allow(
    clippy::too_many_lines,
    reason = "gate preflight and stages form one run flow"
)]
async fn run_with_limits(
    pool: &LocalPool,
    profile: &str,
    model: &str,
    engine: Engine,
    config: &LocalServingConfig,
    limits: GateLimits,
) -> GateRecord {
    let started = Instant::now();
    let rows = pool.rows(profile);
    let row = rows
        .as_deref()
        .and_then(|rows| rows.iter().find(|row| row.id == model));
    let Some(row) = row.cloned() else {
        return missing_record(model, engine, started, GateReason::RowMissing, None);
    };
    let model_file = match resolve_model_file(&row, &config.models_dir, &config.hf_cache) {
        Ok(path) => path,
        Err(reason) => {
            return missing_record(
                model,
                engine,
                started,
                GateReason::FileMissing,
                Some(reason),
            );
        }
    };
    let estimate_gb = estimate_gb(&row, &model_file);
    if let Some(budget) = budget_gb(config.memory_gb, total_ram_bytes())
        && estimate_gb > budget
    {
        return final_record(
            model,
            engine,
            started,
            GateVerdict::NoFit,
            GateStage::G0,
            GateReason::EstimateOverBudget,
            Some(format!(
                "pick a smaller quantization or lower the context; the model needs {estimate_gb:.1} GB and the budget is {budget:.1} GB"
            )),
            Some(&model_file),
            None,
            json!({"estimated_gb": estimate_gb, "budget_gb": budget}),
        );
    }
    let slot = match pool.gate_slot(profile, model, estimate_gb) {
        Ok(slot) => slot,
        Err(reason) => return slot_deferred_record(model, engine, started, &model_file, &reason),
    };
    let port = match free_port() {
        Ok(port) => port,
        Err(reason) => {
            return final_record(
                model,
                engine,
                started,
                GateVerdict::BadConfig,
                GateStage::G0,
                GateReason::LoadExit,
                Some(format!("resolve the local port error: {reason}")),
                Some(&model_file),
                None,
                json!({}),
            );
        }
    };
    let mut gate_row = row.clone();
    gate_row.engine = engine;
    let mut gate_config = config.clone();
    gate_config.allow_ungated = true;
    let argv = match build_argv(
        &gate_row,
        &gate_config,
        &model_file,
        port,
        home().as_deref(),
    ) {
        Ok(argv) => argv,
        Err(reason) => {
            return argv_failure_record(model, engine, started, &model_file, &reason);
        }
    };
    let fingerprint = match fingerprint_value(&gate_row, &argv, port, &model_file) {
        Ok(value) => value,
        Err(reason) => {
            return final_record(
                model,
                engine,
                started,
                GateVerdict::BadConfig,
                GateStage::G0,
                GateReason::EngineMissing,
                Some(reason),
                Some(&model_file),
                None,
                json!({}),
            );
        }
    };
    let log_path = gate_log_path(config, profile, model, engine);
    let child = match spawn_logged(&argv, &log_path, &format!("gate {profile}/{model}")) {
        Ok(child) => child,
        Err(reason) => {
            let (verdict, reason_code) = if reason.contains("No such file") {
                (GateVerdict::Missing, GateReason::EngineMissing)
            } else {
                (GateVerdict::BadConfig, GateReason::LoadExit)
            };
            return final_record(
                model,
                engine,
                started,
                verdict,
                GateStage::G0,
                reason_code,
                Some(reason),
                Some(&model_file),
                Some(&fingerprint),
                json!({}),
            );
        }
    };
    run_started(
        child,
        slot,
        &gate_row,
        &model_file,
        &fingerprint,
        &log_path,
        port,
        started,
        limits,
    )
    .await
}

#[allow(
    clippy::too_many_arguments,
    clippy::too_many_lines,
    reason = "the gate stages share one owned run context"
)]
async fn run_started(
    child: Child,
    slot: GateSlot,
    row: &RegistryRow,
    model_file: &Path,
    fingerprint: &str,
    log_path: &Path,
    port: u16,
    started: Instant,
    limits: GateLimits,
) -> GateRecord {
    let _slot = slot;
    let health = reqwest::Client::builder()
        .no_proxy()
        .timeout(Duration::from_secs(2))
        .build();
    let client = health.unwrap_or_default();
    let health_url = format!("http://{LOOPBACK}:{port}/health");
    let load_started = Instant::now();
    let ready = wait_gate_ready(child, limits.load, &client, &health_url, log_path).await;
    let load_s = load_started.elapsed().as_secs_f64();
    let mut child = match ready {
        Ok(child) => child,
        Err(result) => {
            return load_result_record(row, model_file, fingerprint, started, result, load_s);
        }
    };
    let client = reqwest::Client::builder()
        .no_proxy()
        .build()
        .unwrap_or_default();
    let base_url = format!("http://{LOOPBACK}:{port}");
    let smoke = request_stage(
        &mut child,
        &client,
        &base_url,
        1_024,
        128,
        limits.smoke,
        log_path,
    )
    .await;
    let mut metrics = json!({"load_s": load_s});
    if let Err(result) = record_stage_success(&mut metrics, &StageMetric::Smoke, smoke) {
        terminate(child).await;
        return request_result_record(
            row,
            model_file,
            fingerprint,
            started,
            GateStage::G2,
            result,
            metrics,
            GateReason::SmokeTimeout,
        );
    }
    let scale_10k = request_stage(
        &mut child,
        &client,
        &base_url,
        10_240,
        16,
        limits.scale,
        log_path,
    )
    .await;
    if let Err(result) = record_stage_success(&mut metrics, &StageMetric::Scale10k, scale_10k) {
        terminate(child).await;
        return request_result_record(
            row,
            model_file,
            fingerprint,
            started,
            GateStage::G3,
            result,
            metrics,
            GateReason::Scale10kTimeout,
        );
    }
    let scale_20k = request_stage(
        &mut child,
        &client,
        &base_url,
        20_480,
        16,
        limits.scale,
        log_path,
    )
    .await;
    if let Err(result) = record_stage_success(&mut metrics, &StageMetric::Scale20k, scale_20k) {
        terminate(child).await;
        return request_result_record(
            row,
            model_file,
            fingerprint,
            started,
            GateStage::G3,
            result,
            metrics,
            GateReason::Scale20kTimeout,
        );
    }
    terminate(child).await;
    gate_record(
        &row.id,
        row.engine,
        started,
        GateOutcome::Final,
        Some(GateVerdict::Pass),
        GateStage::G3,
        None,
        None,
        Some(model_file),
        Some(fingerprint),
        metrics,
    )
}

type LoadFailure = (GateOutcome, Option<GateVerdict>, GateReason, Option<String>);

async fn wait_gate_ready(
    child: Child,
    timeout: Duration,
    client: &reqwest::Client,
    url: &str,
    log_path: &Path,
) -> Result<Child, LoadFailure> {
    let log = log_path.to_path_buf();
    match wait_ready(child, timeout, POLL_INTERVAL, || async {
        if classify_stderr(&read_log_tail(&log)).is_some() {
            return true;
        }
        client
            .get(url)
            .send()
            .await
            .is_ok_and(|response| response.status().is_success())
    })
    .await
    {
        Ok(child) if classify_stderr(&read_log_tail(log_path)).is_none() => Ok(child),
        Ok(child) => {
            terminate(child).await;
            Err(classified_load_exit(
                &read_log_tail(log_path),
                "after classified stderr",
            ))
        }
        Err(NotReady::Exited(status)) => Err(classified_load_exit(
            &read_log_tail(log_path),
            &status.to_string(),
        )),
        Err(NotReady::TimedOut) => Err(load_timeout(&read_log_tail(log_path))),
    }
}

fn classified_load_exit(stderr: &str, status: &str) -> LoadFailure {
    classified_load_exit_for_ram(stderr, status, ram_mb())
}

fn classified_load_exit_for_ram(stderr: &str, status: &str, total_ram_mb: u64) -> LoadFailure {
    if let Some(found) = classify_stderr(stderr) {
        return match found.class {
            StderrClass::NoFit
                if found
                    .avail_mb
                    .is_some_and(|value| is_contention(value, total_ram_mb)) =>
            {
                (
                    GateOutcome::Deferred,
                    None,
                    GateReason::ContentionAtLoad,
                    Some("stop the other model and rerun the gate".to_owned()),
                )
            }
            StderrClass::NoFit => (
                GateOutcome::Final,
                Some(GateVerdict::NoFit),
                GateReason::NoFitAtLoad,
                Some("lower the context or use the other engine".to_owned()),
            ),
            StderrClass::UnsupportedArch => (
                GateOutcome::Final,
                Some(GateVerdict::Unsupported),
                GateReason::UnsupportedArch,
                Some("use the other engine".to_owned()),
            ),
            StderrClass::BadFlags => (
                GateOutcome::Final,
                Some(GateVerdict::BadConfig),
                GateReason::BadFlags,
                found.flag.map(|flag| {
                    format!("remove {flag} from the extra flags, or update the launcher")
                }),
            ),
        };
    }
    (
        GateOutcome::Final,
        Some(GateVerdict::BadConfig),
        GateReason::LoadExit,
        Some(format!(
            "read the stderr tail for the process exit {status}"
        )),
    )
}

fn load_timeout(stderr: &str) -> LoadFailure {
    if classify_stderr(stderr).is_some() {
        return classified_load_exit(stderr, "after the load limit");
    }
    (
        GateOutcome::Final,
        Some(GateVerdict::TooSlow),
        GateReason::LoadTimeout,
        Some("check disk and memory pressure".to_owned()),
    )
}

struct StageSuccess {
    ttft_s: f64,
    duration_s: f64,
    output_bytes: usize,
    content: String,
    reasoning: String,
    finish_reason: Option<String>,
}

#[derive(Debug)]
enum StageFailure {
    Timeout,
    Rejected(StatusCode),
    Empty,
    ReasoningOnly,
    Incorrect,
    Crashed(LoadFailure),
    Transport(String),
}

#[allow(
    clippy::too_many_lines,
    reason = "the SSE parser keeps the request deadline local"
)]
async fn request_stage(
    child: &mut Child,
    client: &reqwest::Client,
    base_url: &str,
    prompt_tokens: usize,
    max_tokens: usize,
    timeout: Duration,
    log_path: &Path,
) -> Result<StageSuccess, StageFailure> {
    let mut crashed = || stage_child_crashed(child);
    let crash_failure = || {
        StageFailure::Crashed(classified_load_exit(
            &read_log_tail(log_path),
            "during a request",
        ))
    };
    let task = if prompt_tokens == 1_024 {
        "Calculate 17 × 23. Reply with only the integer."
    } else {
        "Continue this text with one short sentence."
    };
    let prompt = format!(
        "gate {} size {prompt_tokens}. {task} {}",
        nonce(),
        "probe token ".repeat(prompt_tokens)
    );
    let body = json!({
        "model": "gate",
        "messages": [{"role": "user", "content": prompt}],
        "stream": true,
        "max_tokens": max_tokens
    });
    let started = Instant::now();
    let deadline = started + timeout;
    let response = tokio::time::timeout(
        deadline.saturating_duration_since(Instant::now()),
        client
            .post(format!("{base_url}/v1/chat/completions"))
            .json(&body)
            .send(),
    )
    .await
    .map_err(|_| StageFailure::Timeout)?
    .map_err(|err| {
        if crashed() {
            crash_failure()
        } else {
            StageFailure::Transport(err.to_string())
        }
    })?;
    if !response.status().is_success() {
        return Err(StageFailure::Rejected(response.status()));
    }
    let mut response = response;
    let mut content = String::new();
    let mut reasoning = String::new();
    let mut finish_reason = None;
    let mut ttft_s = None;
    let mut output_bytes = 0;
    let mut frames = SseFrames::new();
    let mut saw_done = false;
    loop {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Err(StageFailure::Timeout);
        }
        let chunk = tokio::time::timeout(remaining, response.chunk()).await;
        let Ok(chunk) = chunk else {
            return Err(StageFailure::Timeout);
        };
        let chunk = chunk.map_err(|err| {
            if crashed() {
                crash_failure()
            } else {
                StageFailure::Transport(err.to_string())
            }
        })?;
        let Some(chunk) = chunk else {
            if crashed() {
                return Err(crash_failure());
            }
            break;
        };
        for frame in frames.push(&chunk) {
            let Some(data) = parse_data_frame(&frame) else {
                continue;
            };
            if data == "[DONE]" {
                saw_done = true;
                continue;
            }
            let Ok(value) = serde_json::from_str::<Value>(&data) else {
                continue;
            };
            if ttft_s.is_none() {
                ttft_s = Some(started.elapsed().as_secs_f64());
            }
            if let Some(text) = value
                .pointer("/choices/0/delta/content")
                .and_then(Value::as_str)
            {
                content.push_str(text);
                output_bytes += text.len();
            }
            if let Some(text) = value
                .pointer("/choices/0/delta/reasoning_content")
                .and_then(Value::as_str)
            {
                reasoning.push_str(text);
                output_bytes += text.len();
            }
            if let Some(reason) = value
                .pointer("/choices/0/finish_reason")
                .and_then(Value::as_str)
            {
                finish_reason = Some(reason.to_owned());
            }
        }
    }
    if !saw_done {
        return Err(StageFailure::Empty);
    }
    Ok(StageSuccess {
        ttft_s: ttft_s.unwrap_or_else(|| started.elapsed().as_secs_f64()),
        duration_s: started.elapsed().as_secs_f64(),
        output_bytes,
        content,
        reasoning,
        finish_reason,
    })
}

#[cfg(not(test))]
fn stage_child_crashed(child: &mut Child) -> bool {
    child.try_wait().is_ok_and(|status| status.is_some())
}

#[cfg(test)]
fn stage_child_crashed(_child: &mut Child) -> bool {
    false
}

enum StageMetric {
    Smoke,
    Scale10k,
    Scale20k,
}

fn record_stage_success(
    metrics: &mut Value,
    metric: &StageMetric,
    result: Result<StageSuccess, StageFailure>,
) -> Result<(), StageFailure> {
    let stage = result?;
    let decode_s = (stage.duration_s - stage.ttft_s).max(f64::EPSILON);
    match metric {
        StageMetric::Smoke => {
            metrics["ttft_1k_s"] = json!(stage.ttft_s);
            #[allow(
                clippy::cast_precision_loss,
                reason = "byte counts are aggregated metrics"
            )]
            let output_bytes = stage.output_bytes as f64;
            metrics["decode_tps_1k"] = json!((output_bytes / 4.0) / decode_s);
            let shape = check_output_shape(
                &stage.content,
                &stage.reasoning,
                stage.finish_reason.as_deref(),
            );
            metrics["truncated_in_reasoning"] = json!(shape == OutputShape::TruncatedInReasoning);
            metrics["correctness"] = json!(stage.content.trim() == "391");
            return match shape {
                OutputShape::Content if stage.content.trim() == "391" => Ok(()),
                OutputShape::Content => Err(StageFailure::Incorrect),
                OutputShape::Empty => Err(StageFailure::Empty),
                OutputShape::ReasoningOnly => Err(StageFailure::ReasoningOnly),
                OutputShape::TruncatedInReasoning => Err(StageFailure::ReasoningOnly),
            };
        }
        StageMetric::Scale10k => {
            metrics["ttft_10k_s"] = json!(stage.ttft_s);
            metrics["prefill_tps_10k"] = json!(10_240.0 / stage.ttft_s.max(f64::EPSILON));
        }
        StageMetric::Scale20k => {
            metrics["ttft_20k_s"] = json!(stage.ttft_s);
            metrics["prefill_tps_20k"] = json!(20_480.0 / stage.ttft_s.max(f64::EPSILON));
        }
    }
    Ok(())
}

#[allow(
    clippy::too_many_arguments,
    reason = "the helper maps one request failure to the record schema"
)]
fn request_result_record(
    row: &RegistryRow,
    model_file: &Path,
    fingerprint: &str,
    started: Instant,
    stage: GateStage,
    failure: StageFailure,
    metrics: Value,
    timeout_reason: GateReason,
) -> GateRecord {
    let (outcome, verdict, reason, fix_hint) = match failure {
        StageFailure::Timeout => (
            GateOutcome::Final,
            Some(GateVerdict::TooSlow),
            timeout_reason,
            None,
        ),
        StageFailure::Rejected(status) => (
            GateOutcome::Final,
            Some(GateVerdict::BadConfig),
            GateReason::RequestRejected,
            Some(format!("check the chat template after HTTP {status}")),
        ),
        StageFailure::Empty => (
            GateOutcome::Final,
            Some(GateVerdict::BadConfig),
            GateReason::EmptyOutput,
            Some("check the chat template and reasoning settings".to_owned()),
        ),
        StageFailure::ReasoningOnly => (
            GateOutcome::Final,
            Some(GateVerdict::BadConfig),
            GateReason::ReasoningOnly,
            Some("disable reasoning or add a reasoning budget".to_owned()),
        ),
        StageFailure::Incorrect => (
            GateOutcome::Final,
            Some(GateVerdict::BadConfig),
            GateReason::IncorrectOutput,
            Some("use a model that answers the correctness probe".to_owned()),
        ),
        StageFailure::Crashed((outcome, verdict, reason, hint)) => (outcome, verdict, reason, hint),
        StageFailure::Transport(reason) => (
            GateOutcome::Final,
            Some(GateVerdict::BadConfig),
            GateReason::Crashed,
            Some(format!(
                "read the stderr tail after the request failed: {reason}"
            )),
        ),
    };
    record_with_outcome(
        row,
        model_file,
        fingerprint,
        started,
        outcome,
        verdict,
        stage,
        reason,
        fix_hint,
        metrics,
    )
}

fn load_result_record(
    row: &RegistryRow,
    model_file: &Path,
    fingerprint: &str,
    started: Instant,
    failure: LoadFailure,
    load_s: f64,
) -> GateRecord {
    let (outcome, verdict, reason, fix_hint) = failure;
    record_with_outcome(
        row,
        model_file,
        fingerprint,
        started,
        outcome,
        verdict,
        GateStage::G1,
        reason,
        fix_hint,
        json!({"load_s": load_s}),
    )
}

#[allow(
    clippy::too_many_arguments,
    reason = "the gate record mirrors the JSONL contract"
)]
fn record_with_outcome(
    row: &RegistryRow,
    model_file: &Path,
    fingerprint: &str,
    started: Instant,
    outcome: GateOutcome,
    verdict: Option<GateVerdict>,
    stage: GateStage,
    reason: GateReason,
    fix_hint: Option<String>,
    metrics: Value,
) -> GateRecord {
    gate_record(
        &row.id,
        row.engine,
        started,
        outcome,
        verdict,
        stage,
        Some(reason),
        fix_hint,
        Some(model_file),
        Some(fingerprint),
        metrics,
    )
}

fn slot_deferred_record(
    model: &str,
    engine: Engine,
    started: Instant,
    model_file: &Path,
    reason: &str,
) -> GateRecord {
    let (reason, hint) = if reason.contains("duplicate_run") {
        (
            GateReason::DuplicateRun,
            "wait for the other gate or model run",
        )
    } else {
        (
            GateReason::Contention,
            "stop the other model and rerun the gate",
        )
    };
    gate_record(
        model,
        engine,
        started,
        GateOutcome::Deferred,
        None,
        GateStage::G0,
        Some(reason),
        Some(hint.to_owned()),
        Some(model_file),
        None,
        json!({}),
    )
}

fn missing_record(
    model: &str,
    engine: Engine,
    started: Instant,
    reason: GateReason,
    detail: Option<String>,
) -> GateRecord {
    final_record(
        model,
        engine,
        started,
        GateVerdict::Missing,
        GateStage::G0,
        reason,
        detail.or_else(|| {
            Some(match reason {
                GateReason::RowMissing => "add the registry row".to_owned(),
                _ => "fetch the model file".to_owned(),
            })
        }),
        None,
        None,
        json!({}),
    )
}

fn argv_failure_record(
    model: &str,
    engine: Engine,
    started: Instant,
    model_file: &Path,
    reason: &str,
) -> GateRecord {
    let (verdict, gate_reason, fix_hint) =
        if reason.contains("cannot run") || reason.contains("cannot find") {
            (
                GateVerdict::Missing,
                GateReason::EngineMissing,
                "install the engine binary",
            )
        } else if reason.contains("unsupported") || reason.contains("not supported") {
            (
                GateVerdict::Unsupported,
                GateReason::UnsupportedArch,
                "use the other engine",
            )
        } else if reason.contains("extra_flags") {
            (
                GateVerdict::BadConfig,
                GateReason::BadFlags,
                "fix the registry extra flags",
            )
        } else {
            (
                GateVerdict::BadConfig,
                GateReason::LoadExit,
                "fix the launcher configuration",
            )
        };
    final_record(
        model,
        engine,
        started,
        verdict,
        GateStage::G0,
        gate_reason,
        Some(format!("{fix_hint}: {reason}")),
        Some(model_file),
        None,
        json!({}),
    )
}

#[allow(
    clippy::too_many_arguments,
    reason = "the final helper builds the complete gate contract"
)]
fn final_record(
    model: &str,
    engine: Engine,
    started: Instant,
    verdict: GateVerdict,
    stage: GateStage,
    reason: GateReason,
    fix_hint: Option<String>,
    model_file: Option<&Path>,
    fingerprint: Option<&str>,
    metrics: Value,
) -> GateRecord {
    gate_record(
        model,
        engine,
        started,
        GateOutcome::Final,
        Some(verdict),
        stage,
        Some(reason),
        fix_hint,
        model_file,
        fingerprint,
        metrics,
    )
}

#[allow(
    clippy::too_many_arguments,
    reason = "the record mirrors the JSONL schema"
)]
fn gate_record(
    model: &str,
    engine: Engine,
    started: Instant,
    outcome: GateOutcome,
    verdict: Option<GateVerdict>,
    stage: GateStage,
    reason: Option<GateReason>,
    fix_hint: Option<String>,
    model_file: Option<&Path>,
    fingerprint: Option<&str>,
    metrics: Value,
) -> GateRecord {
    let identity = model_file.and_then(|path| {
        std::fs::metadata(path)
            .ok()
            .map(|meta| (path.to_path_buf(), meta))
    });
    GateRecord {
        model: model.to_owned(),
        verdict: verdict.map_or_else(|| "deferred".to_owned(), enum_name),
        path: identity.as_ref().map(|(path, _)| path.clone()),
        size: identity.as_ref().map(|(_, meta)| meta.len()),
        mtime: identity.and_then(|(_, meta)| {
            meta.modified()
                .ok()
                .and_then(|time| time.duration_since(UNIX_EPOCH).ok())
                .map(|age| age.as_secs())
        }),
        engine: Some(engine.as_str().to_owned()),
        outcome: Some(enum_name(outcome)),
        stage: Some(enum_name(stage)),
        reason: reason.map(enum_name),
        fix_hint,
        recommended: None,
        excluded_reason: None,
        fingerprint: fingerprint.map(str::to_owned),
        gate_version: Some(GATE_VERSION),
        implementation: Some(IMPLEMENTATION.to_owned()),
        metrics: Some(metrics),
        started_ms: Some(system_time_ms_now().saturating_sub(duration_ms(started.elapsed()))),
    }
}

trait AppendResult {
    fn and_append(self, path: &Path) -> GateRecord;
}

impl AppendResult for GateRecord {
    fn and_append(self, path: &Path) -> GateRecord {
        if let Err(reason) = append_record(path, &self) {
            tracing::warn!(file = %path.display(), "cannot append local gate result: {reason}");
        }
        self
    }
}

fn fingerprint_value(
    row: &RegistryRow,
    argv: &[String],
    port: u16,
    model_file: &Path,
) -> Result<String, String> {
    let engine = match row.engine {
        Engine::Llama => FingerprintEngine::Llama {
            path: Path::new(
                argv.first()
                    .ok_or_else(|| "gate launcher has no executable".to_owned())?,
            ),
        },
        Engine::Mistralrs => FingerprintEngine::Mistralrs {
            version: env!("CARGO_PKG_VERSION"),
        },
    };
    fingerprint(row, argv, port, engine, model_file)
}

fn gate_log_path(
    config: &LocalServingConfig,
    profile: &str,
    model: &str,
    engine: Engine,
) -> PathBuf {
    config
        .gate_file
        .with_file_name("logs")
        .join(format!("{profile}.{model}.{}.log", engine.as_str()))
}

fn read_log_tail(path: &Path) -> String {
    let Ok(bytes) = std::fs::read(path) else {
        return String::new();
    };
    let start = bytes.len().saturating_sub(STDERR_TAIL_BYTES);
    String::from_utf8_lossy(&bytes[start..]).into_owned()
}

fn free_port() -> std::io::Result<u16> {
    Ok(std::net::TcpListener::bind((LOOPBACK, 0))?
        .local_addr()?
        .port())
}

fn home() -> Option<String> {
    std::env::var("HOME")
        .or_else(|_| std::env::var("USERPROFILE"))
        .ok()
}

fn ram_mb() -> u64 {
    total_ram_bytes().unwrap_or_default() / (1024 * 1024)
}

fn nonce() -> String {
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    format!("{now:x}")
}

fn system_time_ms_now() -> u64 {
    duration_ms(
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default(),
    )
}

fn duration_ms(duration: Duration) -> u64 {
    u64::try_from(duration.as_millis()).unwrap_or(u64::MAX)
}

fn enum_name(value: impl serde::Serialize) -> String {
    serde_json::to_value(value)
        .ok()
        .and_then(|value| value.as_str().map(str::to_owned))
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    async fn exited_child() -> Child {
        #[cfg(unix)]
        let mut child = tokio::process::Command::new("sh")
            .args(["-c", "exit 0"])
            .spawn()
            .unwrap();
        #[cfg(windows)]
        let mut child = tokio::process::Command::new("cmd")
            .args(["/C", "exit 0"])
            .spawn()
            .unwrap();
        child.wait().await.unwrap();
        child
    }

    fn row() -> RegistryRow {
        RegistryRow {
            id: "m".to_owned(),
            repo: "org/m".to_owned(),
            file: "m.gguf".to_owned(),
            size_gb: 1.0,
            ctx: 4096,
            quant: "Q4".to_owned(),
            extra_flags: String::new(),
            bin_override: None,
            engine: Engine::Llama,
        }
    }

    fn success(content: &str, reasoning: &str, finish_reason: Option<&str>) -> StageSuccess {
        StageSuccess {
            ttft_s: 0.5,
            duration_s: 1.5,
            output_bytes: content.len() + reasoning.len(),
            content: content.to_owned(),
            reasoning: reasoning.to_owned(),
            finish_reason: finish_reason.map(str::to_owned),
        }
    }

    #[test]
    fn classifies_load_failures_into_final_and_deferred_records() {
        for (stderr, verdict, reason, outcome) in [
            (
                "does not fit on the devices (avail: 999999999999MB)",
                "no_fit",
                "no_fit_at_load",
                "final",
            ),
            (
                "does not fit on the devices (avail: 1MB)",
                "deferred",
                "contention_at_load",
                "deferred",
            ),
            (
                "unknown architecture 'generic'",
                "unsupported",
                "unsupported_arch",
                "final",
            ),
            (
                "Error: Unrecognized option: '--bad'",
                "bad_config",
                "bad_flags",
                "final",
            ),
        ] {
            let (run_outcome, run_verdict, run_reason, _) =
                classified_load_exit_for_ram(stderr, "exit 1", 16_384);
            assert_eq!(
                run_outcome,
                if outcome == "deferred" {
                    GateOutcome::Deferred
                } else {
                    GateOutcome::Final
                }
            );
            assert_eq!(
                run_verdict.map_or_else(|| "deferred".to_owned(), enum_name),
                verdict
            );
            assert_eq!(enum_name(run_reason), reason);
        }
    }

    #[test]
    fn deferred_slot_errors_keep_the_reason_and_hint() {
        let dir = tempfile::tempdir().unwrap();
        let model = dir.path().join("m.gguf");
        std::fs::write(&model, b"x").unwrap();
        let duplicate = slot_deferred_record(
            "m",
            Engine::Llama,
            Instant::now(),
            &model,
            "deferred duplicate_run",
        );
        assert_eq!(duplicate.reason.as_deref(), Some("duplicate_run"));
        assert_eq!(duplicate.outcome.as_deref(), Some("deferred"));
        assert_eq!(duplicate.verdict, "deferred");
    }

    #[test]
    fn missing_records_name_each_preflight_failure() {
        let row_missing = missing_record(
            "m",
            Engine::Llama,
            Instant::now(),
            GateReason::RowMissing,
            None,
        );
        let file_missing = missing_record(
            "m",
            Engine::Llama,
            Instant::now(),
            GateReason::FileMissing,
            None,
        );
        assert_eq!(row_missing.verdict, "missing");
        assert_eq!(row_missing.reason.as_deref(), Some("row_missing"));
        assert_eq!(file_missing.reason.as_deref(), Some("file_missing"));
        assert_eq!(
            row_missing.fix_hint.as_deref(),
            Some("add the registry row")
        );
        assert_eq!(
            file_missing.fix_hint.as_deref(),
            Some("fetch the model file")
        );
    }

    #[test]
    fn classifies_unknown_load_exit_and_timeout() {
        let (outcome, verdict, reason, hint) =
            classified_load_exit_for_ram("ordinary stderr", "exit 1", 16_384);
        assert_eq!(outcome, GateOutcome::Final);
        assert_eq!(verdict, Some(GateVerdict::BadConfig));
        assert_eq!(reason, GateReason::LoadExit);
        assert!(hint.unwrap().contains("exit 1"));

        let (outcome, verdict, reason, hint) = load_timeout("ordinary stderr");
        assert_eq!(outcome, GateOutcome::Final);
        assert_eq!(verdict, Some(GateVerdict::TooSlow));
        assert_eq!(reason, GateReason::LoadTimeout);
        assert!(hint.unwrap().contains("memory pressure"));
    }

    #[test]
    fn records_every_stage_failure() {
        let dir = tempfile::tempdir().unwrap();
        let model = dir.path().join("m.gguf");
        std::fs::write(&model, b"model").unwrap();
        let cases = [
            (StageFailure::Timeout, "too_slow", "smoke_timeout", None),
            (
                StageFailure::Rejected(StatusCode::BAD_REQUEST),
                "bad_config",
                "request_rejected",
                Some("HTTP 400"),
            ),
            (
                StageFailure::Empty,
                "bad_config",
                "empty_output",
                Some("chat template"),
            ),
            (
                StageFailure::ReasoningOnly,
                "bad_config",
                "reasoning_only",
                Some("reasoning budget"),
            ),
            (
                StageFailure::Incorrect,
                "bad_config",
                "incorrect_output",
                Some("correctness probe"),
            ),
            (
                StageFailure::Crashed((
                    GateOutcome::Deferred,
                    None,
                    GateReason::ContentionAtLoad,
                    Some("wait".to_owned()),
                )),
                "deferred",
                "contention_at_load",
                Some("wait"),
            ),
            (
                StageFailure::Transport("connection reset".to_owned()),
                "bad_config",
                "crashed",
                Some("connection reset"),
            ),
        ];
        for (failure, verdict, reason, hint) in cases {
            let record = request_result_record(
                &row(),
                &model,
                "fingerprint",
                Instant::now(),
                GateStage::G2,
                failure,
                json!({"load_s": 1.0}),
                GateReason::SmokeTimeout,
            );
            assert_eq!(record.verdict, verdict);
            assert_eq!(record.reason.as_deref(), Some(reason));
            assert_eq!(record.stage.as_deref(), Some("g2"));
            assert_eq!(record.fingerprint.as_deref(), Some("fingerprint"));
            if let Some(text) = hint {
                assert!(record.fix_hint.as_deref().unwrap().contains(text));
            }
        }
    }

    #[test]
    fn records_each_stage_metric_and_output_shape() {
        let mut metrics = json!({});
        record_stage_success(
            &mut metrics,
            &StageMetric::Smoke,
            Ok(success("391", "", Some("stop"))),
        )
        .unwrap();
        assert_eq!(metrics["ttft_1k_s"], 0.5);
        assert_eq!(metrics["truncated_in_reasoning"], false);
        assert_eq!(metrics["correctness"], true);

        record_stage_success(
            &mut metrics,
            &StageMetric::Scale10k,
            Ok(success("answer", "", Some("stop"))),
        )
        .unwrap();
        record_stage_success(
            &mut metrics,
            &StageMetric::Scale20k,
            Ok(success("answer", "", Some("length"))),
        )
        .unwrap();
        assert_eq!(metrics["prefill_tps_10k"], 20_480.0);
        assert_eq!(metrics["prefill_tps_20k"], 40_960.0);

        assert!(matches!(
            record_stage_success(
                &mut json!({}),
                &StageMetric::Smoke,
                Ok(success("Tekken is a game", "", Some("stop"))),
            ),
            Err(StageFailure::Incorrect)
        ));
        assert!(matches!(
            record_stage_success(
                &mut json!({}),
                &StageMetric::Smoke,
                Ok(success("", "", Some("stop"))),
            ),
            Err(StageFailure::Empty)
        ));
        assert!(matches!(
            record_stage_success(
                &mut json!({}),
                &StageMetric::Smoke,
                Ok(success("", "thinking", Some("stop"))),
            ),
            Err(StageFailure::ReasoningOnly)
        ));
        assert!(matches!(
            record_stage_success(
                &mut json!({}),
                &StageMetric::Smoke,
                Ok(success("", "thinking", Some("length"))),
            ),
            Err(StageFailure::ReasoningOnly)
        ));
        assert!(matches!(
            record_stage_success(
                &mut json!({}),
                &StageMetric::Smoke,
                Ok(success("", "thinking", Some("length"))),
            ),
            Err(StageFailure::ReasoningOnly)
        ));
        assert!(
            record_stage_success(
                &mut json!({}),
                &StageMetric::Smoke,
                Err(StageFailure::Timeout),
            )
            .is_err()
        );
    }

    #[test]
    fn maps_argv_failures_and_load_records() {
        for (text, verdict, reason) in [
            ("cannot run engine", "missing", "engine_missing"),
            ("cannot find engine", "missing", "engine_missing"),
            ("unsupported engine", "unsupported", "unsupported_arch"),
            ("not supported", "unsupported", "unsupported_arch"),
            ("bad extra_flags", "bad_config", "bad_flags"),
            ("other launcher failure", "bad_config", "load_exit"),
        ] {
            let record = argv_failure_record(
                "m",
                Engine::Llama,
                Instant::now(),
                Path::new("missing.gguf"),
                text,
            );
            assert_eq!(record.verdict, verdict);
            assert_eq!(record.reason.as_deref(), Some(reason));
        }

        let record = load_result_record(
            &row(),
            Path::new("missing.gguf"),
            "fingerprint",
            Instant::now(),
            (
                GateOutcome::Final,
                Some(GateVerdict::TooSlow),
                GateReason::LoadTimeout,
                None,
            ),
            2.5,
        );
        assert_eq!(record.stage.as_deref(), Some("g1"));
        assert_eq!(record.metrics.as_ref().unwrap()["load_s"], 2.5);
    }

    #[test]
    fn records_metadata_and_deferred_contention() {
        let dir = tempfile::tempdir().unwrap();
        let model = dir.path().join("m.gguf");
        std::fs::write(&model, b"model").unwrap();
        let record = gate_record(
            "m",
            Engine::Mistralrs,
            Instant::now(),
            GateOutcome::Final,
            Some(GateVerdict::Pass),
            GateStage::G3,
            None,
            None,
            Some(&model),
            Some("fingerprint"),
            json!({"load_s": 1.0}),
        );
        assert_eq!(record.path.as_deref(), Some(model.as_path()));
        assert_eq!(record.size, Some(5));
        assert!(record.mtime.is_some());
        assert_eq!(record.engine.as_deref(), Some("mistralrs"));
        assert_eq!(record.gate_version, Some(1));
        assert_eq!(record.implementation.as_deref(), Some("llm-hub"));

        let record = slot_deferred_record("m", Engine::Llama, Instant::now(), &model, "contention");
        assert_eq!(record.reason.as_deref(), Some("contention"));
        assert!(record.fix_hint.as_deref().unwrap().contains("other model"));
    }

    #[tokio::test]
    async fn wait_gate_ready_reports_classified_stderr() {
        let temp = tempfile::tempdir().unwrap();
        let log = temp.path().join("gate.log");
        std::fs::write(&log, "error loading model: insufficient memory").unwrap();
        let failure = wait_gate_ready(
            exited_child().await,
            Duration::from_millis(10),
            &reqwest::Client::new(),
            "http://127.0.0.1:1/health",
            &log,
        )
        .await
        .unwrap_err();
        assert_eq!(failure.2, GateReason::NoFitAtLoad);
    }

    #[tokio::test]
    async fn request_stage_parses_stream_and_reports_response_failures() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/v1/chat/completions"))
            .respond_with(
                ResponseTemplate::new(200)
                    .insert_header("content-type", "text/event-stream")
                    .set_body_string(concat!(
                        "data: {\"choices\":[{\"delta\":{\"content\":\"answer\",",
                        "\"reasoning_content\":\"think\"}}]}\n\n",
                        "data: {\"choices\":[{\"delta\":{},\"finish_reason\":\"stop\"}]}\n\n",
                        "data: [DONE]\n\n"
                    )),
            )
            .mount(&server)
            .await;
        let mut child = exited_child().await;
        let success = request_stage(
            &mut child,
            &reqwest::Client::new(),
            &server.uri(),
            1,
            8,
            Duration::from_secs(2),
            Path::new("missing.log"),
        )
        .await
        .unwrap();
        assert_eq!(success.content, "answer");
        assert_eq!(success.reasoning, "think");
        assert_eq!(success.finish_reason.as_deref(), Some("stop"));
        assert_eq!(success.output_bytes, 11);

        let rejected_server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/v1/chat/completions"))
            .respond_with(ResponseTemplate::new(400))
            .mount(&rejected_server)
            .await;
        let mut child = exited_child().await;
        let rejected = request_stage(
            &mut child,
            &reqwest::Client::new(),
            &rejected_server.uri(),
            1,
            8,
            Duration::from_secs(2),
            Path::new("missing.log"),
        )
        .await;
        assert!(matches!(
            rejected,
            Err(StageFailure::Rejected(StatusCode::BAD_REQUEST))
        ));
    }

    #[tokio::test]
    async fn request_stage_rejects_a_stream_without_done() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/v1/chat/completions"))
            .respond_with(
                ResponseTemplate::new(200)
                    .insert_header("content-type", "text/event-stream")
                    .set_body_string("data: not-json\n\nevent: ignored\n\n"),
            )
            .mount(&server)
            .await;
        let mut child = exited_child().await;
        let result = request_stage(
            &mut child,
            &reqwest::Client::new(),
            &server.uri(),
            1,
            8,
            Duration::from_secs(2),
            Path::new("missing.log"),
        )
        .await;
        assert!(matches!(result, Err(StageFailure::Empty)));
    }

    #[test]
    fn utility_helpers_are_deterministic() {
        let config_dir = tempfile::tempdir().unwrap();
        let config = LocalServingConfig::from_env(
            "LOCAL",
            Some(config_dir.path().to_str().unwrap()),
            &|key| match key {
                "KIND" => Some("local".to_owned()),
                "REGISTRY" => Some("registry.txt".to_owned()),
                "GATE_FILE" => Some("state/gates.jsonl".to_owned()),
                _ => None,
            },
            None,
        )
        .unwrap()
        .unwrap();
        assert_eq!(
            gate_log_path(&config, "profile", "model", Engine::Llama),
            PathBuf::from("state/logs/profile.model.llama.log")
        );
        let tail_file = config_dir.path().join("tail.log");
        std::fs::write(&tail_file, b"tail").unwrap();
        assert_eq!(read_log_tail(&tail_file), "tail");
        assert_eq!(read_log_tail(&config_dir.path().join("missing")), "");
        assert!(nonce().len() > 1);
        assert_eq!(duration_ms(Duration::from_millis(3)), 3);
        assert_eq!(enum_name(GateVerdict::Pass), "pass");
        assert!(free_port().unwrap() > 0);
    }
}
