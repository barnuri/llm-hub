//! What the page downloaded: one JSON file in each destination folder.

use std::io;
use std::path::Path;
use std::sync::{Mutex, PoisonError};

use serde::{Deserialize, Serialize};

use crate::utils::atomic_write::write_atomically;

/// The manifest file name inside a destination folder.
pub const MANIFEST_FILE: &str = "llm-hub-downloads.json";

/// One downloaded model.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ManifestEntry {
    pub format: String,
    pub profile: String,
    pub id: String,
    pub repo: String,
    pub commit: String,
    /// The files the page wrote, relative to the folder, with `/` separators.
    pub files: Vec<String>,
    pub size_bytes: Option<u64>,
}

/// The downloaded models of one folder.
#[derive(Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Manifest {
    #[serde(default)]
    pub models: Vec<ManifestEntry>,
}

/// Reads the manifest of `root`. A missing file is an empty manifest.
///
/// # Errors
/// Returns the I/O error, or `InvalidData` for a file that is not a manifest.
pub fn load(root: &Path) -> io::Result<Manifest> {
    match std::fs::read(root.join(MANIFEST_FILE)) {
        Ok(bytes) => serde_json::from_slice(&bytes)
            .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error)),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(Manifest::default()),
        Err(error) => Err(error),
    }
}

/// Adds `entry`, replacing the entry of the same profile and id.
///
/// # Errors
/// Returns a message when the manifest cannot be read or written. A broken file stays as it is.
pub fn record(root: &Path, entry: ManifestEntry) -> Result<(), String> {
    static WRITES: Mutex<()> = Mutex::new(());
    // The guarded data is on disk, so a poisoned lock is still usable.
    let _guard = WRITES.lock().unwrap_or_else(PoisonError::into_inner);
    let fail = |error: io::Error| format!("cannot write the download manifest: {error}");
    let mut manifest = load(root).map_err(fail)?;
    manifest
        .models
        .retain(|other| (&other.profile, &other.id) != (&entry.profile, &entry.id));
    manifest.models.push(entry);
    let bytes = serde_json::to_vec_pretty(&manifest).map_err(|error| fail(error.into()))?;
    std::fs::create_dir_all(root).map_err(fail)?;
    write_atomically(&root.join(MANIFEST_FILE), &bytes).map_err(fail)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(id: &str, commit: &str) -> ManifestEntry {
        ManifestEntry {
            format: "gguf".into(),
            profile: "mac".into(),
            id: id.into(),
            repo: "o/r".into(),
            commit: commit.into(),
            files: vec!["a/b.gguf".into()],
            size_bytes: Some(1),
        }
    }

    #[test]
    fn record_creates_the_folder_and_replaces_the_same_model() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("hub");
        assert_eq!(load(&root).unwrap(), Manifest::default());
        record(&root, entry("a", "1")).unwrap();
        record(&root, entry("b", "1")).unwrap();
        record(&root, entry("a", "2")).unwrap();
        assert_eq!(
            load(&root).unwrap().models,
            [entry("b", "1"), entry("a", "2")]
        );
    }

    #[test]
    fn a_broken_manifest_is_kept() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(MANIFEST_FILE);
        std::fs::write(&path, "broken").unwrap();
        assert!(record(dir.path(), entry("a", "1")).is_err());
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "broken");
        std::fs::remove_file(&path).unwrap();
        std::fs::create_dir(&path).unwrap();
        assert!(load(dir.path()).is_err());
    }
}
