use std::path::{Path, PathBuf};

use super::setup_plan::{SetupOutcome, SetupPlan};

/// One `# >>> llm-hub` ... `# <<< llm-hub` block inside a text config file (TOML, dotenv).
/// A rerun replaces the block and keeps every other line.
#[derive(Debug)]
pub struct MarkedBlock;

impl MarkedBlock {
    const START: &'static str = "# >>> llm-hub";
    const END: &'static str = "# <<< llm-hub";

    /// `existing` without the block, then the block with `body` at the end.
    #[must_use]
    pub fn render(existing: &str, setup_name: &str, body: &str) -> String {
        let rest = Self::without_block(existing);
        let block = format!(
            "{} (written by `llm-hub setup {setup_name}`)\n{}\n{}\n",
            Self::START,
            body.trim_end(),
            Self::END
        );
        if rest.is_empty() {
            block
        } else {
            format!("{rest}\n\n{block}")
        }
    }

    /// `text` without the block, trimmed.
    #[must_use]
    pub fn without_block(text: &str) -> String {
        let mut kept: Vec<&str> = Vec::new();
        let mut in_block = false;
        for line in text.lines() {
            let trimmed = line.trim_start();
            if trimmed.starts_with(Self::START) {
                in_block = true;
            }
            if in_block {
                in_block = !trimmed.starts_with(Self::END);
                continue;
            }
            kept.push(line);
        }
        kept.join("\n").trim().to_string()
    }

    /// True when `text` holds the block.
    #[must_use]
    pub fn has_block(text: &str) -> bool {
        text.lines()
            .any(|line| line.trim_start().starts_with(Self::START))
    }

    /// `configured: <path>` or `not configured: <path>`.
    ///
    /// # Errors
    /// Returns a message when the file cannot be read.
    pub fn status(path: &Path) -> Result<String, String> {
        let present = SetupPlan::read_existing(path)?.is_some_and(|text| Self::has_block(&text));
        let state = if present {
            "configured"
        } else {
            "not configured"
        };
        Ok(format!("{state}: {}", path.display()))
    }

    /// The plan that removes the block from `path` and keeps every other line.
    ///
    /// # Errors
    /// Returns a message when the existing file cannot be read.
    pub fn removal(path: &Path) -> Result<SetupOutcome, String> {
        let Some(existing) = SetupPlan::read_existing(path)? else {
            return Ok(SetupOutcome::Manual(format!(
                "{} does not exist, nothing to remove",
                path.display()
            )));
        };
        if !Self::has_block(&existing) {
            return Ok(SetupOutcome::Manual(format!(
                "{} has no llm-hub block, nothing to remove",
                path.display()
            )));
        }
        let rest = Self::without_block(&existing);
        let content = if rest.is_empty() {
            String::new()
        } else {
            format!("{rest}\n")
        };
        Ok(SetupOutcome::Write(SetupPlan {
            path: path.to_path_buf(),
            content,
        }))
    }

    /// The write plan for `path`. A file that exists and has no `.llm-hub.bak` yet is copied to
    /// `<path>.llm-hub.bak` first, once, so the user's own version survives.
    ///
    /// # Errors
    /// Returns a message when the existing file cannot be read.
    pub fn outcome(path: &Path, setup_name: &str, body: &str) -> Result<SetupOutcome, String> {
        let existing = SetupPlan::read_existing(path)?;
        let content = Self::render(existing.as_deref().unwrap_or_default(), setup_name, body);
        let main = SetupPlan {
            path: path.to_path_buf(),
            content,
        };
        let backup_path = Self::backup_path(path);
        match existing {
            Some(original) if !backup_path.exists() && !original.contains(Self::START) => {
                Ok(SetupOutcome::WriteMany(vec![
                    SetupPlan {
                        path: backup_path,
                        content: original,
                    },
                    main,
                ]))
            }
            _ => Ok(SetupOutcome::Write(main)),
        }
    }

    /// The `.llm-hub.bak` copy of `path`.
    #[must_use]
    pub fn backup_path(path: &Path) -> PathBuf {
        let mut name = path.as_os_str().to_owned();
        name.push(".llm-hub.bak");
        PathBuf::from(name)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_new_file_holds_only_the_block() {
        let text = MarkedBlock::render("", "x", "A=1");
        assert_eq!(
            text,
            "# >>> llm-hub (written by `llm-hub setup x`)\nA=1\n# <<< llm-hub\n"
        );
    }

    #[test]
    fn user_lines_stay_and_a_rerun_is_identical() {
        let first = MarkedBlock::render("USER=1\n", "x", "A=1");
        assert!(first.starts_with("USER=1\n\n# >>> llm-hub"));
        assert_eq!(MarkedBlock::render(&first, "x", "A=1"), first);
    }

    #[test]
    fn a_rerun_replaces_the_old_body() {
        let first = MarkedBlock::render("USER=1\n", "x", "A=1");
        let second = MarkedBlock::render(&first, "x", "A=2");
        assert!(second.contains("A=2") && !second.contains("A=1"));
        assert_eq!(second.matches("USER=1").count(), 1);
    }

    #[test]
    fn the_original_is_backed_up_once() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("c.toml");
        std::fs::write(&path, "USER=1\n").unwrap();

        let first = MarkedBlock::outcome(&path, "x", "A=1").unwrap();
        first.apply(false).unwrap();
        assert_eq!(
            std::fs::read_to_string(dir.path().join("c.toml.llm-hub.bak")).unwrap(),
            "USER=1\n"
        );

        let second = MarkedBlock::outcome(&path, "x", "A=2").unwrap();
        assert!(matches!(second, SetupOutcome::Write(_)));
        second.apply(false).unwrap();
        assert_eq!(
            std::fs::read_to_string(dir.path().join("c.toml.llm-hub.bak")).unwrap(),
            "USER=1\n"
        );
    }
}
