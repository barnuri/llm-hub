use std::path::Path;

use serde_json::{Map, Value};

use super::json_config::JsonConfig;
use super::marked_block::MarkedBlock;
use super::setup_plan::{SetupOutcome, SetupPlan};

/// Shared read and write steps for harnesses whose config is one JSON file (Droid, Qwen Code,
/// Crush). The user's keys stay, the file is backed up once, a rerun gives the same text.
#[derive(Debug)]
pub struct JsonHarness;

impl JsonHarness {
    /// The file text (`None` when absent) and its root object.
    ///
    /// # Errors
    /// Returns a message when the file cannot be read or is not a JSON object.
    pub fn load(path: &Path) -> Result<(Option<String>, Map<String, Value>), String> {
        let existing = SetupPlan::read_existing(path)?;
        let map = JsonConfig::parse_object(existing.as_deref(), &path.display().to_string())?;
        Ok((existing, map))
    }

    /// The write plan for `map`. A file that exists gets a `.llm-hub.bak` copy first, once.
    ///
    /// # Errors
    /// Returns a message when the object cannot be rendered.
    pub fn outcome(
        path: &Path,
        existing: Option<String>,
        map: Map<String, Value>,
    ) -> Result<SetupOutcome, String> {
        let main = SetupPlan {
            path: path.to_path_buf(),
            content: JsonConfig::render(map)?,
        };
        let backup = MarkedBlock::backup_path(path);
        match existing {
            Some(original) if !backup.exists() && original != main.content => {
                Ok(SetupOutcome::WriteMany(vec![
                    SetupPlan {
                        path: backup,
                        content: original,
                    },
                    main,
                ]))
            }
            _ => Ok(SetupOutcome::Write(main)),
        }
    }

    /// The plan that drops the entries `remove` took out, or a note when the file has none.
    ///
    /// # Errors
    /// Returns a message when the file cannot be read or rendered.
    pub fn removal(
        path: &Path,
        remove: impl Fn(&mut Map<String, Value>) -> bool,
    ) -> Result<SetupOutcome, String> {
        let (existing, mut map) = Self::load(path)?;
        if existing.is_none() || !remove(&mut map) {
            return Ok(SetupOutcome::Manual(format!(
                "{} has no llm-hub entry, nothing to remove",
                path.display()
            )));
        }
        Ok(SetupOutcome::Write(SetupPlan {
            path: path.to_path_buf(),
            content: JsonConfig::render(map)?,
        }))
    }

    /// `configured: <path>` or `not configured: <path>`.
    #[must_use]
    pub fn status_line(path: &Path, configured: bool) -> String {
        let state = if configured {
            "configured"
        } else {
            "not configured"
        };
        format!("{state}: {}", path.display())
    }
}
