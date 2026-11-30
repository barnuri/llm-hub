use super::BenchRecord;
use std::error::Error;
use std::fs::File;
use std::io::{BufWriter, Write};
use std::path::Path;

/// Writes benchmark records as JSON.
///
/// # Errors
///
/// Returns an error when the output file cannot be created or written.
pub(crate) fn write_json_report(
    path: &Path,
    records: &[BenchRecord],
) -> Result<(), Box<dyn Error>> {
    let file = File::create(path)?;
    let writer = BufWriter::new(file);
    serde_json::to_writer_pretty(writer, records)?;
    Ok(())
}

/// Writes benchmark records as a markdown table.
///
/// # Errors
///
/// Returns an error when the output file cannot be created or written.
pub(crate) fn write_markdown_report(
    path: &Path,
    records: &[BenchRecord],
) -> Result<(), Box<dyn Error>> {
    let file = File::create(path)?;
    let mut writer = BufWriter::new(file);
    writeln!(writer, "# Local benchmark report")?;
    writeln!(writer)?;
    writeln!(
        writer,
        "| Model | Suite | Case | Status | Wall (s) | Detail |"
    )?;
    writeln!(writer, "|---|---|---|---|---:|---|")?;
    for record in records {
        writeln!(
            writer,
            "| {} | {} | {} | {} | {:.3} | {} |",
            escape_table(&record.model),
            record.suite,
            escape_table(&record.case),
            record.status,
            record.wall_s,
            escape_table(&record.detail)
        )?;
    }
    writer.flush()?;
    Ok(())
}

fn escape_table(value: &str) -> String {
    value.replace('|', "\\|").replace(['\r', '\n'], " ")
}

#[cfg(test)]
mod tests {
    use super::{BenchRecord, write_json_report, write_markdown_report};
    use crate::services::bench::{BenchStatus, BenchSuite};
    use serde_json::json;
    use std::fs;

    #[test]
    fn json_report__writes_the_record_schema() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("results.json");

        write_json_report(&path, &[record()]).unwrap();

        let value: serde_json::Value =
            serde_json::from_str(&fs::read_to_string(path).unwrap()).unwrap();
        assert_eq!(value[0]["schema"], 1);
        assert_eq!(value[0]["suite"], "speed");
        assert_eq!(value[0]["status"], "pass");
    }

    #[test]
    fn markdown_report__writes_rows_and_escapes_content() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("report.md");
        let mut row = record();
        row.case = "case|one".to_owned();
        row.detail = "first\nsecond".to_owned();

        write_markdown_report(&path, &[row]).unwrap();

        let report = fs::read_to_string(path).unwrap();
        assert!(report.contains("| local/m | speed | case\\|one | pass | 1.250 | first second |"));
    }

    #[test]
    fn writers__propagate_io_errors() {
        let missing = tempfile::tempdir()
            .unwrap()
            .path()
            .join("missing")
            .join("report");

        assert!(write_json_report(&missing, &[]).is_err());
        assert!(write_markdown_report(&missing, &[]).is_err());
    }

    fn record() -> BenchRecord {
        BenchRecord {
            schema: 1,
            model: "local/m".to_owned(),
            suite: BenchSuite::Speed,
            case: "prompt-1k".to_owned(),
            status: BenchStatus::Pass,
            metrics: json!({"decode_tps": 10.0}),
            started_at: "2026-11-30T00:00:00Z".to_owned(),
            wall_s: 1.25,
            detail: String::new(),
        }
    }
}
