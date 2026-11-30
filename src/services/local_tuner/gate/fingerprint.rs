//! Canonical fingerprints for local model gate attempts.

use std::path::Path;
use std::time::UNIX_EPOCH;

use serde::Serialize;
use serde_json::json;
use sha2::{Digest, Sha256};

use crate::services::local_serving::registry_rows::RegistryRow;

/// Engine-specific identity included in a gate fingerprint.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FingerprintEngine<'a> {
    /// The resolved llama binary and its file metadata.
    Llama { path: &'a Path },
    /// The version of the binary that embeds the mistral.rs worker.
    Mistralrs { version: &'a str },
}

#[derive(Serialize)]
struct FileIdentity<'a> {
    path: &'a str,
    size: u64,
    mtime: i64,
}

/// Returns the SHA-256 of the canonical gate fingerprint input.
///
/// # Errors
///
/// Returns an error when a path is missing, a metadata time precedes the Unix epoch, or a path
/// is not valid UTF-8.
pub fn fingerprint(
    row: &RegistryRow,
    argv: &[String],
    port: u16,
    engine_bin: FingerprintEngine<'_>,
    model_file: &Path,
) -> Result<String, String> {
    let model_path = utf8(model_file, "model path")?;
    let metadata = std::fs::metadata(model_file)
        .map_err(|err| format!("cannot inspect model {}: {err}", model_file.display()))?;
    let model_identity = FileIdentity {
        path: model_path,
        size: metadata.len(),
        mtime: metadata
            .modified()
            .map_err(|err| format!("cannot read model modification time: {err}"))?
            .duration_since(UNIX_EPOCH)
            .map_err(|_| "model modification time precedes the Unix epoch".to_owned())?
            .as_secs()
            .try_into()
            .map_err(|_| "model modification time does not fit in i64".to_owned())?,
    };
    let launcher = argv_template(row, argv, port);
    let engine = match engine_bin {
        FingerprintEngine::Llama { path } => {
            let path_text = utf8(path, "engine path")?;
            let metadata = std::fs::metadata(path)
                .map_err(|err| format!("cannot inspect engine {}: {err}", path.display()))?;
            json!({
                "path": path_text,
                "size": metadata.len(),
                "mtime": metadata.modified()
                    .map_err(|err| format!("cannot read engine modification time: {err}"))?
                    .duration_since(UNIX_EPOCH)
                    .map_err(|_| "engine modification time precedes the Unix epoch".to_owned())?
                    .as_secs(),
            })
        }
        FingerprintEngine::Mistralrs { version } => json!(version),
    };
    let value = json!({
        "gate_version": 1,
        "engine": row.engine.as_str(),
        "row": row_columns(row),
        "launcher": launcher,
        "engine_bin": engine,
        "env": {},
        "model_file": model_identity,
    });
    let canonical = serde_json::to_vec(&value)
        .map_err(|err| format!("cannot serialize gate fingerprint: {err}"))?;
    Ok(hex(&Sha256::digest(canonical)))
}

fn row_columns(row: &RegistryRow) -> [String; 9] {
    [
        row.id.trim().to_owned(),
        row.repo.trim().to_owned(),
        row.file.trim().to_owned(),
        trim_number(row.size_gb),
        row.ctx.to_string(),
        row.quant.trim().to_owned(),
        row.extra_flags.trim().to_owned(),
        row.bin_override
            .as_deref()
            .unwrap_or_default()
            .trim()
            .to_owned(),
        row.engine.as_str().to_owned(),
    ]
}

fn trim_number(value: f64) -> String {
    if value.fract() == 0.0 {
        format!("{value:.0}")
    } else {
        value.to_string()
    }
}

fn argv_template(row: &RegistryRow, argv: &[String], port: u16) -> String {
    let port = port.to_string();
    let bytes = argv
        .iter()
        .map(|value| {
            if value == &row.id {
                "{model}".to_owned()
            } else if value == &port {
                "{port}".to_owned()
            } else {
                value.clone()
            }
        })
        .collect::<Vec<_>>()
        .join("\0");
    hex(&Sha256::digest(bytes.as_bytes()))
}

fn utf8<'a>(path: &'a Path, label: &str) -> Result<&'a str, String> {
    path.to_str()
        .ok_or_else(|| format!("{label} {} is not valid UTF-8", path.display()))
}

fn hex(bytes: &[u8]) -> String {
    use std::fmt::Write;
    let mut out = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        let _ = write!(out, "{byte:02x}");
    }
    out
}

#[cfg(test)]
mod tests {
    use std::fs::File;

    use super::*;
    use crate::services::local_serving::registry_rows::Engine;

    fn row() -> RegistryRow {
        RegistryRow {
            id: "m".to_owned(),
            repo: "org/m".to_owned(),
            file: "m.gguf".to_owned(),
            size_gb: 2.0,
            ctx: 4096,
            quant: "Q4".to_owned(),
            extra_flags: " --jinja ".to_owned(),
            bin_override: None,
            engine: Engine::Llama,
        }
    }

    #[test]
    fn fingerprint_uses_all_contract_fields() {
        let dir = tempfile::tempdir().unwrap();
        let model = dir.path().join("m.gguf");
        let engine = dir.path().join("llama");
        File::create(&model).unwrap();
        File::create(&engine).unwrap();
        let argv = [
            "llama".to_owned(),
            "serve".to_owned(),
            model.to_string_lossy().into_owned(),
            "8080".to_owned(),
        ];
        let first = fingerprint(
            &row(),
            &argv,
            8080,
            FingerprintEngine::Llama { path: &engine },
            &model,
        )
        .unwrap();
        let second = fingerprint(
            &row(),
            &argv,
            8080,
            FingerprintEngine::Llama { path: &engine },
            &model,
        )
        .unwrap();
        assert_eq!(first, second);
        assert_eq!(first.len(), 64);
        assert!(first.chars().all(|ch| ch.is_ascii_hexdigit()));
    }

    #[test]
    fn model_content_size_changes_the_fingerprint() {
        let dir = tempfile::tempdir().unwrap();
        let model = dir.path().join("m.gguf");
        let engine = dir.path().join("llama");
        std::fs::write(&model, b"a").unwrap();
        std::fs::write(&engine, b"x").unwrap();
        let argv = vec!["llama".to_owned(), "8080".to_owned()];
        let before = fingerprint(
            &row(),
            &argv,
            8080,
            FingerprintEngine::Llama { path: &engine },
            &model,
        )
        .unwrap();
        std::fs::write(&model, b"ab").unwrap();
        let after = fingerprint(
            &row(),
            &argv,
            8080,
            FingerprintEngine::Llama { path: &engine },
            &model,
        )
        .unwrap();
        assert_ne!(before, after);
    }

    #[test]
    fn port_is_replaced_but_other_numbers_are_not_template_values() {
        let mut row = row();
        row.engine = Engine::Mistralrs;
        let argv = vec![
            "hub".to_owned(),
            row.id.clone(),
            "100".to_owned(),
            "4096".to_owned(),
        ];
        assert_eq!(
            argv_template(&row, &argv, 100),
            argv_template(
                &row,
                &[
                    "hub".to_owned(),
                    "m".to_owned(),
                    "200".to_owned(),
                    "4096".to_owned()
                ],
                200,
            )
        );
        assert_ne!(
            argv_template(&row, &argv, 100),
            argv_template(
                &row,
                &[
                    "hub".to_owned(),
                    "m".to_owned(),
                    "200".to_owned(),
                    "8192".to_owned()
                ],
                200,
            )
        );
    }

    #[test]
    fn mistralrs_uses_the_embedded_binary_version() {
        let dir = tempfile::tempdir().unwrap();
        let model = dir.path().join("m.gguf");
        std::fs::write(&model, b"m").unwrap();
        let mut row = row();
        row.engine = Engine::Mistralrs;
        let a = fingerprint(
            &row,
            &["worker".to_owned()],
            100,
            FingerprintEngine::Mistralrs { version: "1" },
            &model,
        )
        .unwrap();
        let b = fingerprint(
            &row,
            &["worker".to_owned()],
            100,
            FingerprintEngine::Mistralrs { version: "2" },
            &model,
        )
        .unwrap();
        assert_ne!(a, b);
    }

    #[test]
    fn missing_model_reports_an_error() {
        let dir = tempfile::tempdir().unwrap();
        let model = dir.path().join("missing.gguf");
        let err = fingerprint(
            &row(),
            &[],
            100,
            FingerprintEngine::Mistralrs { version: "1" },
            &model,
        )
        .unwrap_err();
        assert!(err.contains("cannot inspect model"));
    }

    #[test]
    fn rows_are_trimmed_to_nine_columns() {
        let mut row = row();
        row.id = " m ".to_owned();
        row.bin_override = Some(" /bin/x ".to_owned());
        assert_eq!(
            row_columns(&row),
            [
                "m", "org/m", "m.gguf", "2", "4096", "Q4", "--jinja", "/bin/x", "llama"
            ]
        );
    }

    #[cfg(unix)]
    #[test]
    fn rejects_non_utf8_paths() {
        use std::ffi::OsString;
        use std::os::unix::ffi::OsStringExt;
        use std::path::PathBuf;

        let path = PathBuf::from(OsString::from_vec(vec![0xff]));
        assert!(utf8(&path, "model path").is_err());
    }
}
