use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use serde::{Deserialize, Serialize};

use crate::services::store::{Store, now_ms};

const STORE_KEY: &str = "update_status";

/// The persisted outcome of the most recent update check.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UpdateResult {
    pub kind: UpdateResultKind,
    pub message: String,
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

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
struct SavedUpdateStatus {
    latest_version: Option<String>,
    last_check_ms: Option<u64>,
    last_result: Option<UpdateResult>,
}

/// Shared status for scheduled and on-demand update checks.
#[derive(Debug)]
pub struct UpdateStatus {
    state: Mutex<SavedUpdateStatus>,
    checking: AtomicBool,
    store: Option<Arc<Store>>,
}

impl UpdateStatus {
    /// Loads the last saved update status from the install store.
    pub fn load(store: Option<&Arc<Store>>) -> Self {
        let state = store.and_then(|store| match store.install_setting(STORE_KEY) {
            Ok(Some(text)) => match serde_json::from_str(&text) {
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
        Self {
            state: Mutex::new(state.unwrap_or_default()),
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

    /// Releases the update-check slot.
    pub fn finish(&self) {
        self.checking.store(false, Ordering::Release);
    }

    /// Returns true while an update check is running.
    pub fn checking(&self) -> bool {
        self.checking.load(Ordering::Acquire)
    }

    /// Returns a snapshot of the persisted status fields.
    pub fn snapshot(&self) -> SavedUpdateStatus {
        self.state.lock().unwrap_or_else(|e| e.into_inner()).clone()
    }

    /// Records a completed check and persists it on a best-effort basis.
    pub fn record(
        &self,
        latest_version: Option<String>,
        kind: UpdateResultKind,
        message: String,
    ) {
        let at_ms = now_ms();
        let saved = {
            let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
            state.latest_version = latest_version;
            state.last_check_ms = Some(at_ms);
            state.last_result = Some(UpdateResult {
                kind,
                message,
                at_ms,
            });
            state.clone()
        };
        self.persist(&saved);
    }

    fn persist(&self, state: &SavedUpdateStatus) {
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
    use crate::services::store::StoreKind;

    #[test]
    fn no_store_records_in_memory() {
        let status = UpdateStatus::load(None);

        status.record(
            Some("9.0.0".into()),
            UpdateResultKind::Available,
            "new release available".into(),
        );

        let snapshot = status.snapshot();
        assert_eq!(snapshot.latest_version.as_deref(), Some("9.0.0"));
        assert_eq!(snapshot.last_result.as_ref().map(|r| r.kind), Some(UpdateResultKind::Available));
    }

    #[test]
    fn json_store_round_trips_status() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("state.json");
        let store = Arc::new(Store::open(StoreKind::Json, &path).unwrap());
        let status = UpdateStatus::load(Some(&store));
        status.record(
            Some("9.0.0".into()),
            UpdateResultKind::Applied,
            "updated".into(),
        );
        drop(status);
        drop(store);

        let reopened = Arc::new(Store::open(StoreKind::Json, &path).unwrap());
        let loaded = UpdateStatus::load(Some(&reopened)).snapshot();
        assert_eq!(loaded.latest_version.as_deref(), Some("9.0.0"));
        assert_eq!(loaded.last_result.as_ref().map(|r| r.kind), Some(UpdateResultKind::Applied));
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
