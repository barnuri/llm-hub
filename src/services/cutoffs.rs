use std::collections::HashMap;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use crate::schemas::cutoff::Cutoff;
use chrono::{DateTime, Utc};
use tokio::sync::Notify;

const ALL_SCOPE: &str = "all";
const ACTIVE_MESSAGE: &str = "cutoff active until removed";

/// Runtime cutoff schedules and stream cancellation.
#[derive(Debug)]
pub struct Cutoffs {
    inner: Mutex<Inner>,
    changed: Notify,
    scheduler_wake: Notify,
}

#[derive(Debug)]
struct Inner {
    entries: HashMap<String, Entry>,
    next_id: u64,
}

#[derive(Debug)]
struct Entry {
    cutoff: Cutoff,
}

impl Cutoffs {
    /// Creates an empty cutoff registry.
    #[must_use]
    pub fn new() -> Self {
        Self {
            inner: Mutex::new(Inner {
                entries: HashMap::new(),
                next_id: 1,
            }),
            changed: Notify::new(),
            scheduler_wake: Notify::new(),
        }
    }

    /// Adds one cutoff at `at`.
    ///
    /// # Errors
    /// Returns an error when `scope` is invalid.
    pub fn add(&self, scope: &str, at: DateTime<Utc>) -> Result<Cutoff, String> {
        validate_scope(scope)?;
        let mut inner = self.inner();
        let id = format!("cutoff-{}", inner.next_id);
        inner.next_id += 1;
        let cutoff = Cutoff {
            id: id.clone(),
            scope: scope.to_owned(),
            at: at.to_rfc3339(),
            active: at <= Utc::now(),
        };
        inner.entries.insert(
            id,
            Entry {
                cutoff: cutoff.clone(),
            },
        );
        drop(inner);
        self.changed.notify_waiters();
        self.scheduler_wake.notify_one();
        Ok(cutoff)
    }

    /// Returns whether the all-scope cutoff has fired.
    #[must_use]
    pub fn shutdown_requested(&self) -> bool {
        self.active(ALL_SCOPE)
    }

    /// Waits until the all-scope cutoff fires.
    pub async fn wait_for_shutdown(&self) {
        self.wait_for_active(ALL_SCOPE).await;
    }

    /// Returns all scheduled and active cutoffs.
    #[must_use]
    pub fn list(&self) -> Vec<Cutoff> {
        let mut entries: Vec<_> = self
            .inner()
            .entries
            .values()
            .map(|entry| entry.cutoff.clone())
            .collect();
        entries.sort_by(|left, right| left.at.cmp(&right.at).then_with(|| left.id.cmp(&right.id)));
        entries
    }

    /// Removes a cutoff by id.
    #[must_use]
    pub fn remove(&self, id: &str) -> bool {
        let removed = self.inner().entries.remove(id).is_some();
        if removed {
            self.changed.notify_waiters();
            self.scheduler_wake.notify_one();
        }
        removed
    }

    /// Returns whether a cutoff blocks `scope` now.
    #[must_use]
    pub fn active(&self, scope: &str) -> bool {
        self.inner().entries.values().any(|entry| {
            entry.cutoff.active && (entry.cutoff.scope == ALL_SCOPE || entry.cutoff.scope == scope)
        })
    }

    /// Returns the fixed rejection message for an active scope.
    #[must_use]
    pub fn message(&self, scope: &str) -> Option<&'static str> {
        self.active(scope).then_some(ACTIVE_MESSAGE)
    }

    /// Waits until `scope` becomes active.
    pub async fn wait_for_active(&self, scope: &str) {
        loop {
            let changed = self.changed.notified();
            if self.active(scope) {
                return;
            }
            changed.await;
        }
    }

    /// Loads comma-separated startup cutoffs from `LLM_HUB_CUTOFFS`.
    ///
    /// # Errors
    /// Returns an error for an invalid entry, scope, or time.
    pub fn parse_startup(&self, raw: Option<&str>) -> Result<(), String> {
        let Some(raw) = raw.filter(|value| !value.trim().is_empty()) else {
            return Ok(());
        };
        for item in raw
            .split(',')
            .map(str::trim)
            .filter(|item| !item.is_empty())
        {
            let (scope, time) = item
                .split_once('@')
                .ok_or_else(|| format!("entry must be <scope>@<time>: {item}"))?;
            self.add(
                scope.trim(),
                crate::services::cutoff_time::parse(time.trim())?,
            )?;
        }
        Ok(())
    }

    /// Starts the background scheduler.
    pub fn spawn_scheduler(self: &Arc<Self>) {
        let cutoffs = Arc::clone(self);
        tokio::spawn(async move {
            loop {
                let next = cutoffs.next_deadline();
                match next {
                    Some(delay) => {
                        tokio::select! {
                            () = tokio::time::sleep(delay) => cutoffs.fire_due(),
                            () = cutoffs.scheduler_wake.notified() => {}
                        }
                    }
                    None => cutoffs.scheduler_wake.notified().await,
                }
            }
        });
    }

    fn fire_due(&self) {
        let now = Utc::now();
        for entry in self.inner().entries.values_mut() {
            let at = DateTime::parse_from_rfc3339(&entry.cutoff.at)
                .map(|value| value.with_timezone(&Utc))
                .ok();
            if !entry.cutoff.active && at.is_some_and(|value| value <= now) {
                entry.cutoff.active = true;
            }
        }
        self.changed.notify_waiters();
    }

    fn next_deadline(&self) -> Option<Duration> {
        let now = Utc::now();
        self.inner()
            .entries
            .values()
            .filter(|entry| !entry.cutoff.active)
            .filter_map(|entry| DateTime::parse_from_rfc3339(&entry.cutoff.at).ok())
            .map(|at| (at.with_timezone(&Utc) - now).to_std().unwrap_or_default())
            .min()
    }

    fn inner(&self) -> std::sync::MutexGuard<'_, Inner> {
        self.inner.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

fn validate_scope(scope: &str) -> Result<(), String> {
    if scope.is_empty() {
        return Err("scope must not be empty".to_owned());
    }
    if scope != ALL_SCOPE
        && !scope
            .chars()
            .all(|character| character.is_ascii_alphanumeric() || matches!(character, '-' | '_'))
    {
        return Err("scope must be all or a provider name".to_owned());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn service() -> Arc<Cutoffs> {
        Arc::new(Cutoffs::new())
    }

    #[test]
    fn provider_and_all_cutoffs_block_only_their_scope() {
        let cutoffs = service();
        cutoffs.add("copilot", Utc::now()).unwrap();
        assert!(cutoffs.active("copilot"));
        assert!(!cutoffs.active("openai"));
        cutoffs.add("all", Utc::now()).unwrap();
        assert!(cutoffs.active("openai"));
    }

    #[test]
    fn startup_relative_time_has_a_future_deadline() {
        let cutoffs = service();
        cutoffs.parse_startup(Some("copilot@+2m")).unwrap();
        let cutoff = cutoffs.list().pop().unwrap();
        let deadline = DateTime::parse_from_rfc3339(&cutoff.at).unwrap();
        assert!(deadline.with_timezone(&Utc) > Utc::now());
    }

    #[tokio::test]
    async fn active_add_wakes_waiting_streams() {
        let cutoffs = service();
        let waiting = Arc::clone(&cutoffs);
        let waiter = tokio::spawn(async move { waiting.wait_for_active("copilot").await });
        cutoffs
            .add("copilot", Utc::now() - chrono::Duration::seconds(1))
            .unwrap();
        tokio::time::timeout(std::time::Duration::from_millis(50), waiter)
            .await
            .unwrap()
            .unwrap();
    }

    #[test]
    fn remove_reactivates_the_scope() {
        let cutoffs = service();
        let cutoff = cutoffs.add("copilot", Utc::now()).unwrap();
        assert!(cutoffs.remove(&cutoff.id));
        assert!(!cutoffs.active("copilot"));
        assert!(!cutoffs.remove("missing"));
    }

    #[test]
    fn invalid_scopes_and_startup_entries_are_errors() {
        assert!(service().add("bad scope", Utc::now()).is_err());
        assert!(service().parse_startup(Some("copilot")).is_err());
        assert!(service().parse_startup(Some("copilot@soon")).is_err());
    }
}
