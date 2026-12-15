//! What a cheap probe learned about each model of a keyed free provider: whether the key can call
//! it, how fast it answered and whether it takes tool calls. The free groups and Smart Auto read it.

use std::collections::{HashMap, HashSet};
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, PoisonError};

use serde::{Deserialize, Serialize};

use crate::utils::atomic_write::write_atomically;

/// The probe file, kept in the same directory as the store.
pub const PROBE_FILE: &str = "model-probes.json";
/// A reply slower than this is a timeout: a coding turn cannot wait for it.
pub const SLOW_MS: u64 = 45_000;
/// The longest the first probe of a model waits, so its real latency is recorded once.
pub const FIRST_PROBE_LIMIT_MS: u64 = 90_000;
/// Failures in a row that quarantine a model.
pub const QUARANTINE_AFTER: u32 = 3;
/// How long a quarantined model stays out, and how long a good verdict stays fresh.
pub const DAY_MS: u64 = 86_400_000;
/// The first retry wait after a failure. Each further failure doubles it.
const BACKOFF_BASE_MS: u64 = 600_000;
const DETAIL_MAX: usize = 160;

/// What one probe request showed.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProbeState {
    /// The key called the model and got an answer in time.
    Works,
    /// 402, or a provider code that says the account has no balance or resource package.
    Balance,
    /// 404: the model is listed but not enabled for this account.
    NotEntitled,
    /// 401 or 403: the key is refused.
    Auth,
    /// No answer, or an answer slower than 45 s.
    Timeout,
    /// 429: a rate limit.
    RateLimited,
    /// The provider says it is busy: 503 or an overload code.
    Overloaded,
    /// Any other failure.
    Error,
}

impl ProbeState {
    /// A failure another probe may fix: the model is fine, the moment was bad.
    #[must_use]
    pub fn is_transient(self) -> bool {
        matches!(self, Self::Timeout | Self::RateLimited | Self::Overloaded)
    }

    /// The reason a person reads when no model of a provider works.
    #[must_use]
    pub fn reason(self) -> &'static str {
        match self {
            Self::Works => "works",
            Self::Balance => "balance or resource package missing",
            Self::NotEntitled => "model not enabled for this account",
            Self::Auth => "key refused",
            Self::Timeout => "no answer within 45 s",
            Self::RateLimited => "rate limited",
            Self::Overloaded => "provider overloaded, retry later",
            Self::Error => "request failed",
        }
    }
}

/// Reads a probe reply as a state. `status` is `None` when no reply came back in time.
#[must_use]
pub fn classify(status: Option<u16>, body: &str, elapsed_ms: u64) -> ProbeState {
    let Some(status) = status else {
        return ProbeState::Timeout;
    };
    if (200..300).contains(&status) {
        let answered = serde_json::from_str::<serde_json::Value>(body)
            .is_ok_and(|value| value["choices"].is_array() && value.get("error").is_none());
        return match (answered, elapsed_ms > SLOW_MS) {
            (false, _) => ProbeState::Error,
            (true, true) => ProbeState::Timeout,
            (true, false) => ProbeState::Works,
        };
    }
    let lower = body.to_ascii_lowercase();
    // Z.ai answers 429 with code 1113 when the account has no balance or resource package, and 1305
    // when the model is overloaded. A plain 429 is a rate limit.
    if status == 402
        || lower.contains("\"code\":\"1113\"")
        || lower.contains("\"code\":1113")
        || lower.contains("insufficient balance")
        || lower.contains("no resource package")
    {
        return ProbeState::Balance;
    }
    match status {
        404 => ProbeState::NotEntitled,
        401 | 403 => ProbeState::Auth,
        408 | 504 => ProbeState::Timeout,
        503 => ProbeState::Overloaded,
        429 if lower.contains("1305") || lower.contains("overloaded") => ProbeState::Overloaded,
        429 => ProbeState::RateLimited,
        _ => ProbeState::Error,
    }
}

/// Reads the tool-call probe reply. `Some(true)` when the model called the tool, `Some(false)`
/// when the upstream refused the tool schema or answered without a call, and `None` on a failure
/// that says nothing about tools.
#[must_use]
pub fn tool_verdict(status: Option<u16>, body: &str) -> Option<bool> {
    match status? {
        200..=299 => {
            let value: serde_json::Value = serde_json::from_str(body).ok()?;
            let message = &value["choices"][0]["message"];
            let called = message["tool_calls"]
                .as_array()
                .is_some_and(|calls| !calls.is_empty())
                || value["choices"][0]["finish_reason"] == "tool_calls";
            Some(called)
        }
        400 | 422 => Some(false),
        _ => None,
    }
}

/// Keeps a provider's error text short and free of anything that looks like a key.
#[must_use]
pub fn short_detail(body: &str) -> String {
    let value: Option<serde_json::Value> = serde_json::from_str(body).ok();
    let text = value
        .as_ref()
        .and_then(|v| {
            v["error"]["message"]
                .as_str()
                .or_else(|| v["error"].as_str())
                .or_else(|| v["message"].as_str())
                .or_else(|| v["detail"].as_str())
        })
        .unwrap_or(body);
    text.split_whitespace()
        .filter(|word| {
            word.len() < 24
                || !word
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
        })
        .collect::<Vec<_>>()
        .join(" ")
        .chars()
        .take(DETAIL_MAX)
        .collect()
}

/// The verdict on one model.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProbeEntry {
    pub state: ProbeState,
    /// Milliseconds the last probe took.
    pub latency_ms: u64,
    /// `None` until a model that works was probed with a tool schema, or when that probe failed.
    pub tools: Option<bool>,
    /// Unix milliseconds of the last probe.
    pub probed_at_ms: u64,
    /// Failures in a row. 0 after an answer.
    pub failures: u32,
    /// Unix milliseconds of the last answer, `None` when the model never answered.
    pub last_ok_ms: Option<u64>,
    /// Unix milliseconds when the next probe is due.
    pub next_probe_ms: u64,
    /// Unix milliseconds until which the model stays out after 3 failures in a row.
    pub quarantined_until_ms: Option<u64>,
    /// The provider's own words for the last failure, shortened.
    pub detail: String,
}

/// How the free groups see a model.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Standing {
    /// Answered a probe, and takes tool calls or was not asked.
    Verified,
    /// Never probed. Routed after every verified model.
    Unprobed,
    /// Answered but did not call a tool. Routed after unprobed models.
    NoTools,
    /// Fails for this key. Never routed.
    Unusable,
}

impl Standing {
    /// Lower sorts first in a free group.
    #[must_use]
    pub fn rank(self) -> u8 {
        match self {
            Self::Verified => 0,
            Self::Unprobed => 1,
            Self::NoTools | Self::Unusable => 2,
        }
    }
}

impl ProbeEntry {
    /// The entry after a probe that showed `state`. A failure keeps the old tool verdict and
    /// backs the next probe off, and the third in a row quarantines the model for a day.
    #[must_use]
    pub fn after(
        previous: Option<&ProbeEntry>,
        state: ProbeState,
        latency_ms: u64,
        tools: Option<bool>,
        detail: &str,
        now: u64,
    ) -> ProbeEntry {
        if state == ProbeState::Works {
            return ProbeEntry {
                state,
                latency_ms,
                tools,
                probed_at_ms: now,
                failures: 0,
                last_ok_ms: Some(now),
                next_probe_ms: now + DAY_MS,
                quarantined_until_ms: None,
                detail: String::new(),
            };
        }
        let failures = previous.map_or(0, |entry| entry.failures) + 1;
        let quarantined = failures >= QUARANTINE_AFTER;
        let wait = if quarantined {
            DAY_MS
        } else {
            BACKOFF_BASE_MS << (failures - 1)
        };
        ProbeEntry {
            state,
            latency_ms,
            tools: previous.and_then(|entry| entry.tools),
            probed_at_ms: now,
            failures,
            last_ok_ms: previous.and_then(|entry| entry.last_ok_ms),
            next_probe_ms: now + wait,
            quarantined_until_ms: quarantined.then_some(now + DAY_MS),
            detail: detail.to_owned(),
        }
    }

    /// Whether a free group may route to the model, and with what priority.
    #[must_use]
    pub fn standing(&self, now: u64) -> Standing {
        if self.quarantined_until_ms.is_some_and(|until| until > now) {
            return Standing::Unusable;
        }
        let usable = self.state == ProbeState::Works
            || (self.state.is_transient()
                && self.failures < QUARANTINE_AFTER
                && self.last_ok_ms.is_some());
        match (usable, self.tools) {
            (false, _) => Standing::Unusable,
            (true, Some(false)) => Standing::NoTools,
            (true, _) => Standing::Verified,
        }
    }
}

/// Every probe verdict, kept in memory and saved to the data directory.
#[derive(Debug)]
pub struct ProbeStore {
    path: PathBuf,
    entries: Mutex<HashMap<String, ProbeEntry>>,
    /// A hash of each profile's keys when it was last probed, to see a key change.
    fingerprints: Mutex<HashMap<String, String>>,
    /// Profiles with a probe pass in flight, so a pass never runs twice at once.
    running: Mutex<HashSet<String>>,
}

#[derive(Debug, Default, Serialize, Deserialize)]
struct Saved {
    #[serde(default)]
    entries: HashMap<String, ProbeEntry>,
    #[serde(default)]
    fingerprints: HashMap<String, String>,
}

impl ProbeStore {
    /// Reads the saved verdicts. A missing file is an empty store.
    ///
    /// # Errors
    /// Returns a message when the file cannot be read or parsed.
    pub fn open(dir: &Path) -> Result<Self, String> {
        let path = dir.join(PROBE_FILE);
        let saved = match std::fs::read(&path) {
            Ok(bytes) => serde_json::from_slice::<Saved>(&bytes)
                .map_err(|e| format!("{}: {e}", path.display()))?,
            Err(e) if e.kind() == ErrorKind::NotFound => Saved::default(),
            Err(e) => return Err(format!("{}: {e}", path.display())),
        };
        Ok(Self {
            path,
            entries: Mutex::new(saved.entries),
            fingerprints: Mutex::new(saved.fingerprints),
            running: Mutex::default(),
        })
    }

    /// Marks a pass on `profile` as started. `false` when one already runs.
    pub fn begin(&self, profile: &str) -> bool {
        self.running
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(profile.to_owned())
    }

    /// Marks the pass on `profile` as done.
    pub fn end(&self, profile: &str) {
        self.running
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(profile);
    }

    /// Whether a pass on `profile` runs now.
    #[must_use]
    pub fn is_running(&self, profile: &str) -> bool {
        self.running
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .contains(profile)
    }

    /// Every model a free group must not route to at `now`, read under one lock.
    #[must_use]
    pub fn unusable(&self, now: u64) -> Vec<String> {
        self.lock_entries()
            .iter()
            .filter(|(_, entry)| entry.standing(now) == Standing::Unusable)
            .map(|(id, _)| id.clone())
            .collect()
    }

    /// The verdict on `qualified_id` (`<profile>/<model>`).
    #[must_use]
    pub fn get(&self, qualified_id: &str) -> Option<ProbeEntry> {
        self.lock_entries().get(qualified_id).cloned()
    }

    /// How the free groups see `qualified_id` at `now`.
    #[must_use]
    pub fn standing(&self, qualified_id: &str, now: u64) -> Standing {
        self.lock_entries()
            .get(qualified_id)
            .map_or(Standing::Unprobed, |entry| entry.standing(now))
    }

    /// Saves one verdict.
    pub fn record(&self, qualified_id: &str, entry: ProbeEntry) {
        self.lock_entries().insert(qualified_id.to_owned(), entry);
        self.save();
    }

    /// Remembers the key fingerprint of `profile` and says whether it differs from the saved one.
    pub fn key_changed(&self, profile: &str, fingerprint: &str) -> bool {
        let changed = self
            .fingerprints
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(profile.to_owned(), fingerprint.to_owned())
            .is_none_or(|old| old != fingerprint);
        if changed {
            self.save();
        }
        changed
    }

    fn lock_entries(&self) -> std::sync::MutexGuard<'_, HashMap<String, ProbeEntry>> {
        self.entries.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn save(&self) {
        let saved = Saved {
            entries: self.lock_entries().clone(),
            fingerprints: self
                .fingerprints
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .clone(),
        };
        if let Ok(bytes) = serde_json::to_vec_pretty(&saved) {
            // A failed save loses the verdicts at a restart only. The next pass makes them again.
            let _ = write_atomically(&self.path, &bytes);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const OK_BODY: &str = r#"{"choices":[{"message":{"content":"ok"}}]}"#;

    #[test]
    fn a_fast_answer_works_and_a_slow_one_times_out() {
        assert_eq!(classify(Some(200), OK_BODY, 900), ProbeState::Works);
        assert_eq!(classify(Some(200), OK_BODY, 62_000), ProbeState::Timeout);
        assert_eq!(classify(None, "", 90_000), ProbeState::Timeout);
    }

    #[test]
    fn a_2xx_without_choices_is_an_error() {
        assert_eq!(classify(Some(200), "<html>", 10), ProbeState::Error);
        assert_eq!(
            classify(Some(200), r#"{"error":{"message":"x"},"choices":[]}"#, 10),
            ProbeState::Error
        );
    }

    #[test]
    fn statuses_map_to_the_states_the_owner_named() {
        assert_eq!(classify(Some(402), "", 10), ProbeState::Balance);
        assert_eq!(
            classify(Some(404), "Function 'x': Not found for account", 10),
            ProbeState::NotEntitled
        );
        assert_eq!(classify(Some(401), "", 10), ProbeState::Auth);
        assert_eq!(classify(Some(403), "", 10), ProbeState::Auth);
        assert_eq!(
            classify(Some(429), "slow down", 10),
            ProbeState::RateLimited
        );
        assert_eq!(classify(Some(503), "", 10), ProbeState::Overloaded);
        assert_eq!(classify(Some(500), "", 10), ProbeState::Error);
    }

    #[test]
    fn zai_codes_split_a_429_into_balance_and_overloaded() {
        let balance =
            r#"{"error":{"code":"1113","message":"Insufficient balance or no resource package"}}"#;
        let busy =
            r#"{"error":{"code":"1305","message":"The service may be temporarily overloaded"}}"#;
        assert_eq!(classify(Some(429), balance, 10), ProbeState::Balance);
        assert_eq!(classify(Some(429), busy, 10), ProbeState::Overloaded);
    }

    #[test]
    fn the_tool_probe_reads_a_call_a_refusal_and_a_failure() {
        let called = r#"{"choices":[{"message":{"tool_calls":[{"id":"1"}]}}]}"#;
        assert_eq!(tool_verdict(Some(200), called), Some(true));
        assert_eq!(tool_verdict(Some(200), OK_BODY), Some(false));
        assert_eq!(tool_verdict(Some(400), "tools unsupported"), Some(false));
        assert_eq!(tool_verdict(Some(429), ""), None);
        assert_eq!(tool_verdict(None, ""), None);
    }

    #[test]
    fn detail_is_short_and_drops_key_like_words() {
        let body = format!(
            r#"{{"error":{{"message":"bad key sk-abcdefghijklmnopqrstuvwxyz0123 {}"}}}}"#,
            "x ".repeat(300)
        );
        let detail = short_detail(&body);
        assert!(detail.len() <= DETAIL_MAX);
        assert!(!detail.contains("sk-abcdef"));
        assert!(detail.starts_with("bad key"));
    }

    fn fail(previous: Option<&ProbeEntry>, state: ProbeState, now: u64) -> ProbeEntry {
        ProbeEntry::after(previous, state, 5, None, "d", now)
    }

    #[test]
    fn a_good_probe_is_fresh_for_a_day_and_clears_failures() {
        let bad = fail(None, ProbeState::Timeout, 1_000);
        let good = ProbeEntry::after(Some(&bad), ProbeState::Works, 300, Some(true), "", 2_000);
        assert_eq!(good.failures, 0);
        assert_eq!(good.next_probe_ms, 2_000 + DAY_MS);
        assert_eq!(good.tools, Some(true));
        assert_eq!(good.standing(2_001), Standing::Verified);
    }

    #[test]
    fn failures_back_off_then_quarantine_on_the_third() {
        let first = fail(None, ProbeState::Overloaded, 0);
        let second = fail(Some(&first), ProbeState::Overloaded, 10);
        let third = fail(Some(&second), ProbeState::Overloaded, 20);
        assert_eq!(first.next_probe_ms, BACKOFF_BASE_MS);
        assert_eq!(second.next_probe_ms, 10 + 2 * BACKOFF_BASE_MS);
        assert_eq!(third.quarantined_until_ms, Some(20 + DAY_MS));
        assert_eq!(third.next_probe_ms, 20 + DAY_MS);
        assert_eq!(third.standing(30), Standing::Unusable);
        assert_eq!(third.standing(20 + DAY_MS + 1), Standing::Unusable);
    }

    #[test]
    fn a_hard_failure_is_unusable_a_transient_one_after_an_answer_is_not() {
        let hard = fail(None, ProbeState::NotEntitled, 0);
        assert_eq!(hard.standing(1), Standing::Unusable);
        let never_answered = fail(None, ProbeState::RateLimited, 0);
        assert_eq!(never_answered.standing(1), Standing::Unusable);
        let good = ProbeEntry::after(None, ProbeState::Works, 5, None, "", 0);
        let blip = fail(Some(&good), ProbeState::RateLimited, 10);
        assert_eq!(blip.standing(11), Standing::Verified);
    }

    #[test]
    fn a_model_without_tool_calls_ranks_after_an_unprobed_one() {
        let entry = ProbeEntry::after(None, ProbeState::Works, 5, Some(false), "", 0);
        assert_eq!(entry.standing(1), Standing::NoTools);
        assert!(Standing::Verified.rank() < Standing::Unprobed.rank());
        assert!(Standing::Unprobed.rank() < Standing::NoTools.rank());
    }

    #[test]
    fn a_failure_keeps_the_old_tool_verdict() {
        let good = ProbeEntry::after(None, ProbeState::Works, 5, Some(true), "", 0);
        let bad = fail(Some(&good), ProbeState::Timeout, 5);
        assert_eq!(bad.tools, Some(true));
    }

    #[test]
    fn the_store_saves_and_reloads_and_reports_key_changes() {
        let dir = tempfile::tempdir().unwrap();
        let store = ProbeStore::open(dir.path()).unwrap();
        assert_eq!(store.standing("p/m", 0), Standing::Unprobed);
        store.record(
            "p/m",
            ProbeEntry::after(None, ProbeState::Works, 5, None, "", 7),
        );
        assert!(store.key_changed("p", "aa"));
        assert!(!store.key_changed("p", "aa"));
        assert!(store.key_changed("p", "bb"));

        let again = ProbeStore::open(dir.path()).unwrap();
        assert_eq!(again.get("p/m").unwrap().probed_at_ms, 7);
        assert!(!again.key_changed("p", "bb"));
    }

    #[test]
    fn one_pass_runs_per_profile_and_unusable_models_are_listed() {
        let dir = tempfile::tempdir().unwrap();
        let store = ProbeStore::open(dir.path()).unwrap();
        assert!(store.begin("p"));
        assert!(!store.begin("p"));
        assert!(store.is_running("p"));
        store.end("p");
        assert!(!store.is_running("p"));
        store.record("p/bad", fail(None, ProbeState::NotEntitled, 0));
        store.record(
            "p/ok",
            ProbeEntry::after(None, ProbeState::Works, 5, None, "", 0),
        );
        assert_eq!(store.unusable(1), vec!["p/bad".to_owned()]);
    }

    #[test]
    fn a_corrupt_file_is_an_error() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join(PROBE_FILE), "{").unwrap();
        assert!(ProbeStore::open(dir.path()).is_err());
    }
}
