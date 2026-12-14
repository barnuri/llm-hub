//! Round-robin over the upstream keys of one profile. A key that got 429 cools for
//! [`KEY_COOLDOWN`], a key the upstream rejected (401 or 403) stays out until the hub restarts.
//! A profile with one key never reaches this module.

use std::collections::HashMap;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use serde::Serialize;

/// How long a key that got 429 is skipped.
pub const KEY_COOLDOWN: Duration = Duration::from_mins(1);

/// What the pool knows about one key.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum KeyState {
    Ready,
    Cooling,
    Invalid,
}

/// One key of a profile, never its value.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct KeyHealth {
    /// 1 for `API_KEY`, 2 for `API_KEY_2`, and so on.
    pub index: usize,
    /// The last 4 characters of the key.
    pub last4: String,
    pub state: KeyState,
    /// Seconds until a cooling key is used again. 0 otherwise.
    pub cooling_seconds: u64,
}

#[derive(Debug, Default)]
struct Slot {
    cooled_until: Option<Instant>,
    invalid: bool,
}

impl Slot {
    fn state(&self, now: Instant) -> KeyState {
        if self.invalid {
            KeyState::Invalid
        } else if self.cooled_until.is_some_and(|until| until > now) {
            KeyState::Cooling
        } else {
            KeyState::Ready
        }
    }
}

#[derive(Debug, Default)]
struct ProfileKeys {
    cursor: usize,
    slots: Vec<Slot>,
}

impl ProfileKeys {
    fn fit(&mut self, count: usize) {
        if self.slots.len() != count {
            self.slots.clear();
            self.slots.resize_with(count, Slot::default);
            self.cursor = 0;
        }
    }
}

/// In-memory key state per profile. One short lock, no I/O.
#[derive(Debug, Default)]
pub struct KeyPool {
    profiles: Mutex<HashMap<String, ProfileKeys>>,
}

impl KeyPool {
    /// The index of the next key to send. It walks round-robin over the ready keys. When none is
    /// ready it takes the cooling key that ends first, and when every key is invalid it takes the next one.
    pub fn pick(&self, profile: &str, count: usize, now: Instant) -> usize {
        if count == 0 {
            return 0;
        }
        let mut profiles = self.lock();
        let keys = profiles.entry(profile.to_owned()).or_default();
        keys.fit(count);
        let ready = (0..count)
            .map(|step| (keys.cursor + step) % count)
            .find(|&index| keys.slots[index].state(now) == KeyState::Ready);
        let chosen = ready
            .or_else(|| {
                (0..count)
                    .filter(|&index| keys.slots[index].state(now) == KeyState::Cooling)
                    .min_by_key(|&index| keys.slots[index].cooled_until)
            })
            .unwrap_or(keys.cursor % count);
        keys.cursor = (chosen + 1) % count;
        chosen
    }

    /// Feeds the status one key got: 429 cools it, 401 or 403 invalidates it, a 2xx clears it.
    pub fn report(&self, profile: &str, index: usize, status: u16, now: Instant) {
        let mut profiles = self.lock();
        let Some(slot) = profiles
            .get_mut(profile)
            .and_then(|keys| keys.slots.get_mut(index))
        else {
            return;
        };
        match status {
            429 => slot.cooled_until = Some(now + KEY_COOLDOWN),
            401 | 403 => slot.invalid = true,
            200..=299 => *slot = Slot::default(),
            _ => {}
        }
    }

    /// The state of each of `keys`, in order. Keys never used are ready.
    pub fn snapshot(&self, profile: &str, keys: &[&str], now: Instant) -> Vec<KeyHealth> {
        let mut profiles = self.lock();
        let entry = profiles.entry(profile.to_owned()).or_default();
        entry.fit(keys.len());
        keys.iter()
            .zip(&entry.slots)
            .enumerate()
            .map(|(index, (key, slot))| KeyHealth {
                index: index + 1,
                last4: last4(key),
                state: slot.state(now),
                cooling_seconds: slot
                    .cooled_until
                    .filter(|_| !slot.invalid)
                    .map_or(0, |until| {
                        let left = until.saturating_duration_since(now);
                        left.as_secs() + u64::from(left.subsec_nanos() > 0)
                    }),
            })
            .collect()
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, HashMap<String, ProfileKeys>> {
        self.profiles
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }
}

fn last4(key: &str) -> String {
    let chars: Vec<char> = key.chars().collect();
    chars[chars.len().saturating_sub(4)..].iter().collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rotates_round_robin_over_ready_keys() {
        let pool = KeyPool::default();
        let now = Instant::now();
        let picks: Vec<usize> = (0..5).map(|_| pool.pick("p", 3, now)).collect();
        assert_eq!(picks, [0, 1, 2, 0, 1]);
    }

    #[test]
    fn skips_a_cooling_key_until_it_ends() {
        let pool = KeyPool::default();
        let now = Instant::now();
        pool.pick("p", 2, now);
        pool.report("p", 0, 429, now);
        assert_eq!(pool.pick("p", 2, now), 1);
        assert_eq!(pool.pick("p", 2, now), 1);
        let later = now + KEY_COOLDOWN + Duration::from_secs(1);
        assert_eq!(pool.pick("p", 2, later), 0);
    }

    #[test]
    fn skips_an_invalid_key_for_good() {
        let pool = KeyPool::default();
        let now = Instant::now();
        pool.pick("p", 2, now);
        pool.report("p", 1, 401, now);
        pool.report("p", 0, 403, now);
        pool.report("p", 0, 200, now);
        let later = now + Duration::from_hours(1);
        assert_eq!(pool.pick("p", 2, later), 0);
        pool.report("p", 1, 403, later);
        let picks: Vec<usize> = (0..3).map(|_| pool.pick("p", 2, later)).collect();
        assert_eq!(picks, [0, 0, 0]);
    }

    #[test]
    fn takes_the_key_that_cools_least_when_none_is_ready() {
        let pool = KeyPool::default();
        let now = Instant::now();
        pool.pick("p", 2, now);
        pool.report("p", 1, 429, now);
        pool.report("p", 0, 429, now + Duration::from_secs(5));
        assert_eq!(pool.pick("p", 2, now + Duration::from_secs(6)), 1);
    }

    #[test]
    fn every_key_invalid_still_returns_an_index() {
        let pool = KeyPool::default();
        let now = Instant::now();
        pool.pick("p", 2, now);
        pool.report("p", 0, 401, now);
        pool.report("p", 1, 401, now);
        assert!(pool.pick("p", 2, now) < 2);
    }

    #[test]
    fn an_answer_clears_a_cooldown_and_other_statuses_change_nothing() {
        let pool = KeyPool::default();
        let now = Instant::now();
        pool.pick("p", 2, now);
        pool.report("p", 0, 429, now);
        pool.report("p", 0, 500, now);
        assert_eq!(
            pool.snapshot("p", &["aaaa1111", "bbbb2222"], now)[0].state,
            KeyState::Cooling
        );
        pool.report("p", 0, 200, now);
        assert_eq!(
            pool.snapshot("p", &["aaaa1111", "bbbb2222"], now)[0].state,
            KeyState::Ready
        );
    }

    #[test]
    fn report_for_an_unknown_profile_or_index_is_ignored() {
        let pool = KeyPool::default();
        let now = Instant::now();
        pool.report("none", 0, 429, now);
        pool.pick("p", 1, now);
        pool.report("p", 5, 429, now);
        assert_eq!(pool.pick("p", 0, now), 0);
    }

    #[test]
    fn snapshot_shows_last4_state_and_cooling_seconds_never_the_key() {
        let pool = KeyPool::default();
        let now = Instant::now();
        pool.pick("p", 3, now);
        pool.report("p", 0, 429, now);
        pool.report("p", 1, 401, now);
        let rows = pool.snapshot("p", &["sk-aaaa1111", "sk-bbbb2222", "ab"], now);
        assert_eq!(rows[0].last4, "1111");
        assert_eq!(rows[0].state, KeyState::Cooling);
        assert_eq!(rows[0].cooling_seconds, 60);
        assert_eq!(rows[1].state, KeyState::Invalid);
        assert_eq!(rows[1].cooling_seconds, 0);
        assert_eq!((rows[2].last4.as_str(), rows[2].index), ("ab", 3));
        let json = serde_json::to_string(&rows).unwrap();
        assert!(!json.contains("sk-aaaa"));
    }

    #[test]
    fn a_changed_key_count_resets_the_record() {
        let pool = KeyPool::default();
        let now = Instant::now();
        pool.pick("p", 2, now);
        pool.report("p", 0, 429, now);
        assert_eq!(
            pool.snapshot("p", &["aaaa", "bbbb", "cccc"], now)[0].state,
            KeyState::Ready
        );
    }
}
