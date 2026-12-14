//! The saved order in which the free groups try providers, set from the dashboard.

use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, PoisonError};

use arc_swap::ArcSwap;

use crate::utils::atomic_write::write_atomically;

/// The order file, kept in the same directory as the store.
pub const ORDER_FILE: &str = "free-order.json";

/// Provider names, first is tried first. Empty means the built-in order.
#[derive(Debug)]
pub struct FreeOrderStore {
    path: PathBuf,
    active: ArcSwap<Vec<String>>,
    write_lock: Mutex<()>,
}

impl FreeOrderStore {
    /// Reads the saved order. A missing file is an empty order.
    ///
    /// # Errors
    /// Returns a message when the file cannot be read or parsed.
    pub fn open(dir: &Path) -> Result<Self, String> {
        let path = dir.join(ORDER_FILE);
        let order = match std::fs::read(&path) {
            Ok(bytes) => serde_json::from_slice::<Vec<String>>(&bytes)
                .map_err(|e| format!("{}: {e}", path.display()))?,
            Err(e) if e.kind() == ErrorKind::NotFound => Vec::new(),
            Err(e) => return Err(format!("{}: {e}", path.display())),
        };
        Ok(Self {
            path,
            active: ArcSwap::from_pointee(order),
            write_lock: Mutex::new(()),
        })
    }

    #[must_use]
    pub fn current(&self) -> Vec<String> {
        self.active.load().as_ref().clone()
    }

    /// Saves `names` (known provider names only, no repeats) and uses them at once.
    ///
    /// # Errors
    /// Returns a message for an unknown or repeated name, or a failed write.
    pub fn save(&self, names: &[String]) -> Result<(), String> {
        let mut seen = std::collections::HashSet::new();
        for name in names {
            if crate::services::provider_presets::find(name).is_none() {
                return Err(format!("unknown provider: {name}"));
            }
            if !seen.insert(name.to_ascii_lowercase()) {
                return Err(format!("repeated provider: {name}"));
            }
        }
        let _guard = self
            .write_lock
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let bytes = serde_json::to_vec_pretty(names).map_err(|e| e.to_string())?;
        write_atomically(&self.path, &bytes)
            .map_err(|e| format!("{}: {e}", self.path.display()))?;
        self.active.store(std::sync::Arc::new(names.to_vec()));
        Ok(())
    }
}

/// Lower sorts first: the position in `order`, else 0 for the built-in big-context provider and 1
/// for the rest when `order` is empty, else after every named provider.
#[must_use]
pub fn rank(order: &[String], provider: Option<&str>) -> usize {
    if order.is_empty() {
        return usize::from(crate::services::free_eligibility::provider_rank(provider));
    }
    provider
        .and_then(|name| {
            order
                .iter()
                .position(|item| item.eq_ignore_ascii_case(name))
        })
        .unwrap_or(order.len())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn names(items: &[&str]) -> Vec<String> {
        items.iter().map(|item| (*item).to_owned()).collect()
    }

    #[test]
    fn empty_order_keeps_gemini_first() {
        assert!(rank(&[], Some("gemini")) < rank(&[], Some("groq")));
    }

    #[test]
    fn saved_order_wins_and_unlisted_providers_go_last() {
        let order = names(&["groq", "gemini"]);
        assert!(rank(&order, Some("groq")) < rank(&order, Some("gemini")));
        assert!(rank(&order, Some("gemini")) < rank(&order, Some("zai")));
        assert_eq!(rank(&order, None), rank(&order, Some("zai")));
    }

    #[test]
    fn save_persists_and_reopens() {
        let dir = tempfile::tempdir().unwrap();
        let store = FreeOrderStore::open(dir.path()).unwrap();
        assert!(store.current().is_empty());
        store.save(&names(&["zai", "groq"])).unwrap();
        assert_eq!(store.current(), names(&["zai", "groq"]));
        let again = FreeOrderStore::open(dir.path()).unwrap();
        assert_eq!(again.current(), names(&["zai", "groq"]));
    }

    #[test]
    fn save_rejects_unknown_and_repeated_names() {
        let dir = tempfile::tempdir().unwrap();
        let store = FreeOrderStore::open(dir.path()).unwrap();
        assert!(
            store
                .save(&names(&["nope"]))
                .unwrap_err()
                .contains("unknown")
        );
        assert!(
            store
                .save(&names(&["groq", "GROQ"]))
                .unwrap_err()
                .contains("repeated")
        );
        assert!(store.current().is_empty());
    }

    #[test]
    fn broken_file_is_an_error() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join(ORDER_FILE), "{").unwrap();
        assert!(FreeOrderStore::open(dir.path()).is_err());
    }
}
