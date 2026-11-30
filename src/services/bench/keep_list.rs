use serde::Deserialize;
use std::error::Error;
use std::fmt;
use std::fs;
use std::path::Path;

/// Describes an invalid keep-list file.
#[derive(Debug, Eq, PartialEq)]
pub(crate) struct KeepListError {
    message: String,
}

impl fmt::Display for KeepListError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.message)
    }
}

impl Error for KeepListError {}

/// Reads model ids from a text or JSON keep list.
///
/// # Errors
///
/// Returns an error when the file cannot be read or contains an invalid row.
pub(crate) fn parse_keep_list(path: &Path) -> Result<Vec<String>, KeepListError> {
    let content = fs::read_to_string(path).map_err(|error| KeepListError {
        message: format!("failed to read keep list {}: {error}", path.display()),
    })?;

    if is_json_path(path) {
        return parse_json(&content);
    }

    parse_text(&content)
}

fn is_json_path(path: &Path) -> bool {
    path.extension().and_then(|value| value.to_str()) == Some("json")
}

fn parse_text(content: &str) -> Result<Vec<String>, KeepListError> {
    content
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty() && !line.starts_with('#'))
        .map(validate_model)
        .collect()
}

fn parse_json(content: &str) -> Result<Vec<String>, KeepListError> {
    let rows: Vec<KeepListRow> = serde_json::from_str(content).map_err(|error| KeepListError {
        message: format!("failed to parse JSON keep list: {error}"),
    })?;

    rows.into_iter()
        .map(|row| validate_model(&row.hub_model))
        .collect()
}

fn validate_model(model: &str) -> Result<String, KeepListError> {
    let model = model.trim();
    if model.starts_with("local/") && model.len() > "local/".len() {
        return Ok(model.to_owned());
    }

    Err(KeepListError {
        message: format!("invalid local model id: {model}"),
    })
}

#[derive(Debug, Deserialize)]
struct KeepListRow {
    hub_model: String,
}

#[cfg(test)]
mod tests {
    use super::{parse_json, parse_keep_list, parse_text};
    use std::fs;

    #[test]
    fn file__dispatches_json_and_text_paths() {
        let dir = tempfile::tempdir().unwrap();
        let text_path = dir.path().join("keep-list.txt");
        let json_path = dir.path().join("keep-list.json");
        fs::write(&text_path, "local/m\n").unwrap();
        fs::write(&json_path, r#"[{"hub_model":"local/big"}]"#).unwrap();

        assert_eq!(parse_keep_list(&text_path).unwrap(), ["local/m"]);
        assert_eq!(parse_keep_list(&json_path).unwrap(), ["local/big"]);
    }

    #[test]
    fn file__reports_read_errors() {
        let dir = tempfile::tempdir().unwrap();
        let missing = dir.path().join("missing.txt");

        let error = parse_keep_list(&missing).unwrap_err();

        assert!(error.to_string().starts_with("failed to read keep list"));
    }

    #[test]
    fn text__keeps_models_and_ignores_comments_and_blank_lines() {
        let models = parse_text("# retained models\n\n local/m \nlocal/big\n").unwrap();

        assert_eq!(models, ["local/m", "local/big"]);
    }

    #[test]
    fn text__rejects_non_local_models() {
        let error = parse_text("remote/model").unwrap_err();

        assert_eq!(error.to_string(), "invalid local model id: remote/model");
    }

    #[test]
    fn json__reads_hub_model_fields_and_ignores_other_fields() {
        let models = parse_json(r#"[{"hub_model":"local/m","score":1}]"#).unwrap();

        assert_eq!(models, ["local/m"]);
    }

    #[test]
    fn json__reports_invalid_json() {
        let error = parse_json("{").unwrap_err();

        assert!(
            error
                .to_string()
                .starts_with("failed to parse JSON keep list:")
        );
    }

    #[test]
    fn json__requires_hub_model() {
        let error = parse_json(r#"[{"model":"local/m"}]"#).unwrap_err();

        assert!(
            error
                .to_string()
                .starts_with("failed to parse JSON keep list:")
        );
    }
}
