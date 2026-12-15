use std::fs;
use std::path::{Path, PathBuf};

use crate::utils::atomic_write::write_atomically_private;

/// What `llm-hub setup <harness>` does: write one config file, or tell the user what to set.
#[derive(Debug, PartialEq, Eq)]
pub enum SetupOutcome {
    Write(SetupPlan),
    WriteMany(Vec<SetupPlan>),
    Manual(String),
    /// Deletes a file llm-hub wrote on its own (never one the user owns).
    Remove(PathBuf),
}

impl SetupOutcome {
    /// Carries the outcome out, or only describes it when `dry_run` is set.
    ///
    /// # Errors
    /// Returns a message when the config file cannot be written.
    pub fn apply(&self, dry_run: bool) -> Result<String, String> {
        match self {
            Self::Write(plan) => plan.apply(dry_run),
            Self::WriteMany(plans) => plans
                .iter()
                .map(|plan| plan.apply(dry_run))
                .collect::<Result<Vec<_>, _>>()
                .map(|messages| messages.join("\n")),
            Self::Manual(text) => Ok(text.clone()),
            Self::Remove(path) => Self::remove(path, dry_run),
        }
    }
}

impl SetupOutcome {
    fn remove(path: &Path, dry_run: bool) -> Result<String, String> {
        let shown = path.display();
        if !path.exists() {
            return Ok(format!("{shown} does not exist, nothing to remove"));
        }
        if dry_run {
            return Ok(format!("dry run, would remove {shown}"));
        }
        fs::remove_file(path).map_err(|e| format!("cannot remove {shown}: {e}"))?;
        Ok(format!("removed {shown}"))
    }
}

/// The full new content of one harness config file.
#[derive(Debug, PartialEq, Eq)]
pub struct SetupPlan {
    pub path: PathBuf,
    pub content: String,
}

impl SetupPlan {
    /// The file's text, or `None` when it does not exist yet.
    ///
    /// # Errors
    /// Returns a message when the file exists but cannot be read.
    pub fn read_existing(path: &Path) -> Result<Option<String>, String> {
        match fs::read_to_string(path) {
            Ok(text) => Ok(Some(text)),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(format!("cannot read {}: {e}", path.display())),
        }
    }

    /// Writes the content through a temp file and a rename. A file that already holds the
    /// content stays untouched. `dry_run` writes nothing and returns the content.
    ///
    /// # Errors
    /// Returns a message when the directory, temp file or rename fails.
    pub fn apply(&self, dry_run: bool) -> Result<String, String> {
        let shown = self.path.display();
        if dry_run {
            return Ok(format!("dry run, would write {shown}:\n{}", self.content));
        }
        if Self::read_existing(&self.path)?.as_deref() == Some(self.content.as_str()) {
            return Ok(format!("{shown} is already up to date"));
        }
        let dir = self.path.parent().unwrap_or_else(|| Path::new("."));
        fs::create_dir_all(dir).map_err(|e| format!("cannot create {}: {e}", dir.display()))?;
        write_atomically_private(&self.path, self.content.as_bytes())
            .map_err(|e| format!("cannot write {shown}: {e}"))?;
        Ok(format!("wrote {shown}"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn plan(dir: &Path, content: &str) -> SetupPlan {
        SetupPlan {
            path: dir.join("a/b.json"),
            content: content.to_string(),
        }
    }

    #[test]
    fn apply_creates_the_file_and_its_directories() {
        let dir = tempfile::tempdir().unwrap();

        let message = plan(dir.path(), "x").apply(false).unwrap();

        assert!(message.starts_with("wrote "));
        assert_eq!(
            fs::read_to_string(dir.path().join("a/b.json")).unwrap(),
            "x"
        );
        assert!(!dir.path().join("a/.b.json.llm-hub-tmp").exists());
    }

    #[test]
    fn apply_twice_leaves_the_second_run_unchanged() {
        let dir = tempfile::tempdir().unwrap();
        plan(dir.path(), "x").apply(false).unwrap();

        let message = plan(dir.path(), "x").apply(false).unwrap();

        assert!(message.ends_with("is already up to date"));
    }

    #[test]
    fn apply_replaces_other_content() {
        let dir = tempfile::tempdir().unwrap();
        plan(dir.path(), "x").apply(false).unwrap();

        plan(dir.path(), "y").apply(false).unwrap();

        assert_eq!(
            fs::read_to_string(dir.path().join("a/b.json")).unwrap(),
            "y"
        );
    }

    #[test]
    fn dry_run_shows_the_content_and_writes_nothing() {
        let dir = tempfile::tempdir().unwrap();

        let message = SetupOutcome::Write(plan(dir.path(), "body"))
            .apply(true)
            .unwrap();

        assert!(message.starts_with("dry run, would write "));
        assert!(message.ends_with("\nbody"));
        assert!(!dir.path().join("a").exists());
    }

    #[test]
    fn manual_outcome_is_the_text() {
        assert_eq!(
            SetupOutcome::Manual("t".into()).apply(false),
            Ok("t".to_string())
        );
    }

    #[test]
    fn multiple_files_are_shown_without_writes_and_then_applied() {
        let dir = tempfile::tempdir().unwrap();
        let first = plan(dir.path(), "first");
        let second = SetupPlan {
            path: dir.path().join("other.json"),
            content: "second".into(),
        };
        let outcome = SetupOutcome::WriteMany(vec![first, second]);

        assert!(outcome.apply(true).unwrap().contains("second"));
        assert!(!dir.path().join("a").exists());
        let message = outcome.apply(false).unwrap();
        assert_eq!(
            std::fs::read_to_string(dir.path().join("a/b.json")).unwrap(),
            "first"
        );
        assert_eq!(
            std::fs::read_to_string(dir.path().join("other.json")).unwrap(),
            "second"
        );
        assert!(message.contains("other.json"));
    }

    #[cfg(unix)]
    #[test]
    fn config_writes_keep_credentials_owner_only() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a/b.json");
        plan(dir.path(), r#"{"password":"example"}"#)
            .apply(false)
            .unwrap();

        assert_eq!(
            fs::metadata(path).unwrap().permissions().mode() & 0o777,
            0o600
        );
    }

    #[test]
    fn read_existing_tells_missing_from_present() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("f");
        assert_eq!(SetupPlan::read_existing(&path), Ok(None));
        fs::write(&path, "t").unwrap();
        assert_eq!(SetupPlan::read_existing(&path), Ok(Some("t".to_string())));
        assert!(SetupPlan::read_existing(dir.path()).is_err());
    }
}
