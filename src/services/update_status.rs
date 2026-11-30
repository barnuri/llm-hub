use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use serde::{Deserialize, Serialize};

use crate::services::store::{Store, now_ms};

const STORE_KEY: &str = "update_status";

/// The persisted outcome of the most recent update check.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UpdateResult {
    /// Result category.
    pub kind: UpdateResultKind,
    /// Human-readable result summary.
    pub message: String,
    /// Unix time in milliseconds when the result was recorded.
    pub at_ms: u64,
}

/// The category of an update check result.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum UpdateResultKind {
    Applied,
    UpToDate,
    Available,
    Failed,
    Skipped,
}

/// Serializable fields exposed by the update-status endpoint.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct UpdateStatusSnapshot {
    /// Latest release version found by the most recent check.
    pub latest_version: Option<String>,
    /// Unix time in milliseconds when the next scheduled check begins.
    #[serde(default)]
    pub next_check_at: Option<u64>,
    /// Unix time in milliseconds when the most recent check completed.
    pub last_check_ms: Option<u64>,
    /// Result of the most recent check or install.
    pub last_result: Option<UpdateResult>,
    /// Commits between the current and latest release tags.
    #[serde(default)]
    pub changes: Vec<UpdateChange>,
    /// Number of commits omitted after the display cap.
    #[serde(default)]
    pub changes_truncated: usize,
    /// Browser URL for the full release comparison.
    #[serde(default)]
    pub compare_url: String,
    /// Path used by the most recent applied update.
    #[serde(default)]
    pub last_install_path: Option<InstallPath>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum InstallPath {
    Handover,
    Swap,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UpdateChange {
    pub subject: String,
    pub sha: String,
    pub author: Option<String>,
    pub url: String,
}

/// Shared status for scheduled and on-demand update checks.
#[derive(Debug)]
pub struct UpdateStatus {
    state: Mutex<UpdateStatusSnapshot>,
    checking: AtomicBool,
    store: Option<Arc<Store>>,
}

pub(crate) struct CheckGuard<'a>(&'a UpdateStatus);

impl Drop for CheckGuard<'_> {
    fn drop(&mut self) {
        self.0.finish();
    }
}

impl UpdateStatus {
    /// Loads the last saved update status from the install store.
    pub fn load(store: Option<&Arc<Store>>) -> Self {
        let state = store.and_then(|store| match store.install_setting(STORE_KEY) {
            Ok(Some(text)) => match serde_json::from_str::<UpdateStatusSnapshot>(&text) {
                Ok(saved) => Some(saved),
                Err(error) => {
                    tracing::debug!("cannot parse saved update status: {error}");
                    None
                }
            },
            Ok(None) => None,
            Err(error) => {
                tracing::debug!("cannot load saved update status: {error}");
                None
            }
        });
        let mut state = state.unwrap_or_default();
        state.next_check_at = None;
        Self {
            state: Mutex::new(state),
            checking: AtomicBool::new(false),
            store: store.map(Arc::clone),
        }
    }

    /// Acquires the single update-check slot, or returns false if one is running.
    pub fn try_begin(&self) -> bool {
        self.checking
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .is_ok()
    }

    /// Acquires a guard that releases the update-check slot on drop.
    pub fn check_guard(&self) -> Option<CheckGuard<'_>> {
        self.try_begin().then_some(CheckGuard(self))
    }

    /// Releases the update-check slot.
    pub fn finish(&self) {
        self.checking.store(false, Ordering::Release);
    }

    /// Returns true while an update check is running.
    pub fn checking(&self) -> bool {
        self.checking.load(Ordering::Acquire)
    }

    /// Updates the next scheduler deadline without creating an update result.
    pub fn set_next_check_at(&self, next_check_at: Option<u64>) {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        state.next_check_at = next_check_at;
    }

    /// Returns a snapshot of the persisted status fields.
    pub fn snapshot(&self) -> UpdateStatusSnapshot {
        self.state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    /// Records a completed check and persists it on a best-effort basis.
    #[allow(
        clippy::too_many_arguments,
        reason = "Each argument is one persisted update-status field"
    )]
    pub fn record(
        &self,
        latest_version: Option<String>,
        kind: UpdateResultKind,
        message: String,
        changes: Vec<UpdateChange>,
        changes_truncated: usize,
        compare_url: String,
        last_install_path: Option<InstallPath>,
    ) {
        let at_ms = now_ms();
        let saved = {
            let mut state = self
                .state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            state.latest_version = latest_version;
            state.last_check_ms = Some(at_ms);
            state.last_result = Some(UpdateResult {
                kind,
                message,
                at_ms,
            });
            state.changes = changes;
            state.changes_truncated = changes_truncated;
            state.compare_url = compare_url;
            if last_install_path.is_some() {
                state.last_install_path = last_install_path;
            }
            state.clone()
        };
        self.persist(&saved);
    }

    fn persist(&self, state: &UpdateStatusSnapshot) {
        let Some(store) = &self.store else {
            return;
        };
        let result = serde_json::to_string(state)
            .map_err(|error| error.to_string())
            .and_then(|text| store.set_install_setting(STORE_KEY, &text));
        if let Err(error) = result {
            tracing::debug!("cannot save update status: {error}");
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use super::*;

    #[test]
    fn no_store_records_in_memory() {
        let status = UpdateStatus::load(None);

        status.record(
            Some("9.0.0".into()),
            UpdateResultKind::Available,
            "new release available".into(),
            Vec::new(),
            0,
            String::new(),
            None,
        );

        let snapshot = status.snapshot();
        assert_eq!(snapshot.latest_version.as_deref(), Some("9.0.0"));
        assert_eq!(
            snapshot.last_result.as_ref().map(|r| r.kind),
            Some(UpdateResultKind::Available)
        );
    }

    #[test]
    fn json_store_round_trips_status() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("state.json");
        let store = Arc::new(Store::open("json", path.to_str()).unwrap());
        let status = UpdateStatus::load(Some(&store));
        status.record(
            Some("9.0.0".into()),
            UpdateResultKind::Applied,
            "updated".into(),
            vec![UpdateChange {
                subject: "Add scheduled checks".into(),
                sha: "1234567".into(),
                author: Some("octocat".into()),
                url: "https://example.test/commit/1234567".into(),
            }],
            2,
            "https://example.test/compare/v8...v9".into(),
            Some(InstallPath::Swap),
        );
        drop(status);
        drop(store);

        let reopened = Arc::new(Store::open("json", path.to_str()).unwrap());
        let loaded = UpdateStatus::load(Some(&reopened)).snapshot();
        assert_eq!(loaded.latest_version.as_deref(), Some("9.0.0"));
        assert_eq!(
            loaded.last_result.as_ref().map(|r| r.kind),
            Some(UpdateResultKind::Applied)
        );
        assert_eq!(loaded.changes.len(), 1);
        assert_eq!(loaded.changes[0].subject, "Add scheduled checks");
        assert_eq!(loaded.changes_truncated, 2);
        assert_eq!(loaded.compare_url, "https://example.test/compare/v8...v9");
        assert_eq!(loaded.last_install_path, Some(InstallPath::Swap));
    }

    #[test]
    fn only_one_check_can_begin() {
        let status = UpdateStatus::load(None);

        assert!(status.try_begin());
        assert!(!status.try_begin());
        status.finish();
        assert!(status.try_begin());
    }
}
