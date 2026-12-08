//! Reads and writes the append-only local model gate file.

#[cfg(test)]
use std::collections::HashMap;
use std::fs::OpenOptions;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::UNIX_EPOCH;

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::configs::LocalServingConfig;

/// One JSON line in the local model gate file.
#[derive(Clone, Debug, Deserialize, Serialize, PartialEq)]
pub struct GateRecord {
    /// Registry model id.
    pub model: String,
    /// Final verdict or the legacy verdict value.
    pub verdict: String,
    /// Model file path when the writer recorded it.
    #[serde(default)]
    pub path: Option<PathBuf>,
    /// Model file size in bytes when the writer recorded it.
    #[serde(default)]
    pub size: Option<u64>,
    /// Model file modification time as Unix seconds when recorded.
    #[serde(default)]
    pub mtime: Option<u64>,
    /// Inference engine used for this attempt.
    #[serde(default)]
    pub engine: Option<String>,
    /// Whether the attempt was final or deferred.
    #[serde(default)]
    pub outcome: Option<String>,
    /// Gate stage that produced the result.
    #[serde(default)]
    pub stage: Option<String>,
    /// Stable reason code for the result.
    #[serde(default)]
    pub reason: Option<String>,
    /// Suggested fix when the record represents a configuration problem.
    #[serde(default)]
    pub fix_hint: Option<String>,
    /// Whether the benchmark keep-list recommends this model.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub recommended: Option<bool>,
    /// Benchmark keep-list reason the model was excluded.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub excluded_reason: Option<String>,
    /// Configuration fingerprint when the writer computed one.
    #[serde(default)]
    pub fingerprint: Option<String>,
    /// Gate specification version used by the writer.
    #[serde(default)]
    pub gate_version: Option<u64>,
    /// Gate implementation name stored as `impl` in JSON.
    #[serde(default, rename = "impl")]
    pub implementation: Option<String>,
    /// Optional measurements collected by the gate.
    #[serde(default)]
    pub metrics: Option<Value>,
    /// Attempt start time as Unix milliseconds when recorded.
    #[serde(default)]
    pub started_ms: Option<u64>,
}

/// True when `record` is a pass for the `mistralrs` engine.
fn is_mistralrs_pass(record: &GateRecord) -> bool {
    record.verdict == "pass"
        && record
            .engine
            .as_deref()
            .is_none_or(|engine| engine == "mistralrs")
}

/// True when `text` holds a valid `pass` record for `id` and the current model file identity.
/// Lines with invalid JSON are ignored. Fingerprints do not affect this start-time check.
pub fn gate_passed(text: &str, id: &str, path: &Path, size: u64, mtime: Option<u64>) -> bool {
    let Some(mtime) = mtime else {
        return false;
    };
    text.lines()
        .filter_map(|line| serde_json::from_str::<GateRecord>(line).ok())
        .any(|record| {
            record.model == id
                && is_mistralrs_pass(&record)
                && record.size == Some(size)
                && record.mtime == Some(mtime)
                && record
                    .path
                    .as_deref()
                    .is_none_or(|recorded| recorded == path)
        })
}

/// Returns the latest parseable record for each model row.
#[cfg(test)]
pub fn latest_by_row(text: &str) -> HashMap<String, GateRecord> {
    let mut latest = HashMap::new();
    for line in text.lines() {
        let Ok(record) = serde_json::from_str::<GateRecord>(line) else {
            continue;
        };
        latest.insert(record.model.clone(), record);
    }
    latest
}

/// Appends one record as JSONL and flushes it to durable storage.
///
/// # Errors
///
/// Returns an error when the parent directory or record cannot be opened, serialized, written or
/// synchronized.
pub fn append_record(path: &Path, record: &GateRecord) -> Result<(), String> {
    if path.components().any(|part| part.as_os_str() == "~") {
        return Err(format!(
            "the gate file {} still has an unexpanded ~: HOME was not set when the hub read \
LLM_HUB_<PROFILE>_GATE_FILE, so the hub refuses to create a literal ~ directory",
            path.display()
        ));
    }
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).map_err(|err| {
            format!(
                "cannot create the gate directory {}: {err}",
                parent.display()
            )
        })?;
    }
    let line = serde_json::to_vec(record)
        .map_err(|err| format!("cannot serialize the gate record: {err}"))?;
    let mut file = OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
        .map_err(|err| format!("cannot open the gate file {}: {err}", path.display()))?;
    file.write_all(&line)
        .and_then(|()| file.write_all(b"\n"))
        .map_err(|err| format!("cannot append the gate file {}: {err}", path.display()))?;
    file.sync_all()
        .map_err(|err| format!("cannot sync the gate file {}: {err}", path.display()))
}

/// Refuses a `mistralrs` row that has no passed gate for its model file. The row passes when
/// its id is in `UNGATED_MODELS` or `ALLOW_UNGATED` is set.
///
/// # Errors
///
/// Returns a message naming the id, file and gate file when the gate is missing, or when the model
/// file or gate file cannot be read.
pub fn check_gate(config: &LocalServingConfig, id: &str, model_path: &Path) -> Result<(), String> {
    if config.allow_ungated || config.ungated_models.contains(id) {
        return Ok(());
    }
    let meta = std::fs::metadata(model_path)
        .map_err(|err| format!("model {id}: cannot stat {}: {err}", model_path.display()))?;
    let mtime = meta
        .modified()
        .ok()
        .and_then(|time| time.duration_since(UNIX_EPOCH).ok())
        .map(|age| age.as_secs());
    let gate_file = &config.gate_file;
    let text = match std::fs::read_to_string(gate_file) {
        Ok(text) => text,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => String::new(),
        Err(err) => {
            return Err(format!(
                "model {id}: cannot read the gate file {}: {err}",
                gate_file.display()
            ));
        }
    };
    if gate_passed(&text, id, model_path, meta.len(), mtime) {
        return Ok(());
    }
    Err(format!(
        "model {id}: the mistralrs engine refuses to start: no passed gate for {} in {}; \
         run the gate, add {id} to UNGATED_MODELS or set ALLOW_UNGATED=true",
        model_path.display(),
        gate_file.display()
    ))
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::*;

    const PATH: &str = "/models/m.gguf";

    fn record(model: &str, verdict: &str) -> GateRecord {
        GateRecord {
            model: model.to_owned(),
            verdict: verdict.to_owned(),
            path: Some(PathBuf::from(PATH)),
            size: Some(7),
            mtime: Some(9),
            engine: None,
            outcome: None,
            stage: None,
            reason: None,
            fix_hint: None,
            recommended: None,
            excluded_reason: None,
            fingerprint: None,
            gate_version: None,
            implementation: None,
            metrics: None,
            started_ms: None,
        }
    }

    fn config(dir: &Path, ungated: &[&str], allow: bool) -> LocalServingConfig {
        LocalServingConfig {
            registry: PathBuf::from("/r.txt"),
            memory_gb: None,
            idle_timeout: None,
            model_idle_timeouts: HashMap::new(),
            start_timeout: Duration::from_secs(1),
            stream_idle_timeout: Duration::from_secs(1),
            llama_bin: PathBuf::from("llama"),
            mistralrs_bin: PathBuf::from("mistralrs"),
            models_dir: dir.to_path_buf(),
            hf_cache: dir.to_path_buf(),
            gate_file: dir.join("gates.jsonl"),
            ungated_models: ungated.iter().map(|id| (*id).to_owned()).collect(),
            allow_ungated: allow,
        }
    }

    fn model(dir: &Path, len: usize) -> PathBuf {
        let path = dir.join("m.gguf");
        std::fs::write(&path, vec![0_u8; len]).unwrap();
        path
    }

    #[test]
    fn matching_file_identity_passes_but_changes_do_not() {
        let text = serde_json::to_string(&record("m", "pass")).unwrap();
        assert!(gate_passed(&text, "m", Path::new(PATH), 7, Some(9)));
        assert!(!gate_passed(&text, "m", Path::new(PATH), 8, Some(9)));
        assert!(!gate_passed(&text, "m", Path::new(PATH), 7, Some(10)));
        assert!(!gate_passed(&text, "m", Path::new(PATH), 7, None));
    }

    #[test]
    fn legacy_records_and_records_for_mistralrs_pass() {
        let legacy = r#"{"model":"m","size":7,"mtime":9,"verdict":"pass"}"#;
        let mistralrs = r#"{"model":"m","path":"/models/m.gguf","size":7,"mtime":9,"verdict":"pass","engine":"mistralrs"}"#;
        assert!(gate_passed(legacy, "m", Path::new(PATH), 7, Some(9)));
        assert!(gate_passed(mistralrs, "m", Path::new(PATH), 7, Some(9)));
    }

    #[test]
    fn llama_and_non_pass_records_do_not_pass() {
        let llama = r#"{"model":"m","size":7,"mtime":9,"verdict":"pass","engine":"llama"}"#;
        let fail = r#"{"model":"m","size":7,"mtime":9,"verdict":"fail"}"#;
        let other = r#"{"model":"other","size":7,"mtime":9,"verdict":"pass"}"#;
        let text = format!("{llama}\n{fail}\n{other}\nnot json");
        assert!(!gate_passed(&text, "m", Path::new(PATH), 7, Some(9)));
        assert!(!gate_passed("", "m", Path::new(PATH), 7, Some(9)));
    }

    #[test]
    fn an_old_path_and_a_fingerprint_change_do_not_bypass_file_identity() {
        let old_path = r#"{"model":"m","path":"/old/m.gguf","size":7,"mtime":9,"verdict":"pass"}"#;
        assert!(!gate_passed(old_path, "m", Path::new(PATH), 7, Some(9)));
        let changed_fingerprint = format!(
            r#"{{"model":"m","path":"{PATH}","size":7,"mtime":9,"verdict":"pass","fingerprint":"old"}}"#
        );
        assert!(gate_passed(
            &changed_fingerprint,
            "m",
            Path::new(PATH),
            7,
            Some(9)
        ));
    }

    #[test]
    fn optional_fields_round_trip_and_latest_by_row_uses_file_order() {
        let first = r#"{"model":"m","verdict":"pass","engine":"mistralrs","outcome":"final","stage":"g3","reason":null,"fix_hint":"none","fingerprint":"a","gate_version":1,"impl":"llm-hub","metrics":{"load_s":1.0},"started_ms":12}"#;
        let second = r#"{"model":"other","verdict":"no_fit"}
{"model":"m","verdict":"no_fit","reason":"contention"}"#;
        let parsed: GateRecord = serde_json::from_str(first).unwrap();
        assert_eq!(parsed.implementation.as_deref(), Some("llm-hub"));
        assert_eq!(parsed.metrics.as_ref().unwrap()["load_s"], 1.0);
        let latest = latest_by_row(&format!("not json\n{first}\n{second}"));
        assert_eq!(latest.len(), 2);
        assert_eq!(latest["m"].verdict, "no_fit");
        assert_eq!(latest["other"].verdict, "no_fit");
    }

    #[test]
    fn append_record_creates_directories_and_adds_json_lines() {
        let dir = tempfile::tempdir().unwrap();
        let gate = dir.path().join("nested/gates.jsonl");
        append_record(&gate, &record("m", "pass")).unwrap();
        append_record(&gate, &record("m", "no_fit")).unwrap();
        let text = std::fs::read_to_string(gate).unwrap();
        assert_eq!(text.lines().count(), 2);
        let latest = latest_by_row(&text);
        assert_eq!(latest["m"].verdict, "no_fit");
    }

    #[test]
    fn append_record_reports_directory_errors() {
        let dir = tempfile::tempdir().unwrap();
        let gate = dir.path().join("file/gates.jsonl");
        std::fs::write(dir.path().join("file"), "not a directory").unwrap();
        let err = append_record(&gate, &record("m", "pass")).unwrap_err();
        assert!(
            err.starts_with("cannot create the gate directory "),
            "{err}"
        );
    }

    #[test]
    fn append_record_refuses_an_unexpanded_tilde_instead_of_creating_a_literal_dir() {
        let err = append_record(
            Path::new("~/.config/llama/mistralrs-gates.jsonl"),
            &record("m", "pass"),
        )
        .unwrap_err();
        assert!(err.contains("unexpanded ~"), "{err}");
        assert!(!Path::new("~").exists());
    }

    #[test]
    fn check_gate_passes_with_a_matching_record_and_fails_a_replaced_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = model(dir.path(), 3);
        let cfg = config(dir.path(), &[], false);
        let meta = std::fs::metadata(&path).unwrap();
        let mtime = meta
            .modified()
            .unwrap()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_secs();
        let mut matching = record("m", "pass");
        matching.path = Some(path.clone());
        matching.size = Some(meta.len());
        matching.mtime = Some(mtime);
        append_record(&cfg.gate_file, &matching).unwrap();
        assert_eq!(check_gate(&cfg, "m", &path), Ok(()));
        std::fs::write(&path, vec![0_u8; 5]).unwrap();
        assert!(check_gate(&cfg, "m", &path).is_err());
    }

    #[test]
    fn check_gate_refuses_without_a_file_and_names_the_way_out() {
        let dir = tempfile::tempdir().unwrap();
        let path = model(dir.path(), 3);
        let cfg = config(dir.path(), &[], false);
        let err = check_gate(&cfg, "m", &path).unwrap_err();
        assert!(err.starts_with("model m: the mistralrs engine refuses to start"));
        assert!(err.contains("UNGATED_MODELS") && err.contains("ALLOW_UNGATED"));
    }

    #[test]
    fn check_gate_accepts_both_overrides() {
        let dir = tempfile::tempdir().unwrap();
        let path = model(dir.path(), 3);
        assert_eq!(
            check_gate(&config(dir.path(), &["m"], false), "m", &path),
            Ok(())
        );
        assert_eq!(
            check_gate(&config(dir.path(), &[], true), "m", &path),
            Ok(())
        );
    }

    #[test]
    fn check_gate_reports_missing_model_and_unreadable_gate_file() {
        let dir = tempfile::tempdir().unwrap();
        let cfg = config(dir.path(), &[], false);
        let err = check_gate(&cfg, "m", &dir.path().join("absent.gguf")).unwrap_err();
        assert!(err.starts_with("model m: cannot stat "), "{err}");

        let path = model(dir.path(), 3);
        let unreadable = LocalServingConfig {
            gate_file: dir.path().to_path_buf(),
            ..config(dir.path(), &[], false)
        };
        let err = check_gate(&unreadable, "m", &path).unwrap_err();
        assert!(
            err.starts_with("model m: cannot read the gate file "),
            "{err}"
        );
    }
}
