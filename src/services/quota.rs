//! Provider-aware quota detection. Every upstream reply (headers on every response, the body of
//! a 402, 413 or 429) updates a window per (profile, key, model). A window holds the limit, the
//! use, what remains, when it resets and how sure the hub is. The routing reads it before a
//! request is sent: a model with no quota left is skipped until its reset, and a short wait is
//! smoothed instead of failed.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, PoisonError};
use std::time::Duration;

use axum::http::HeaderMap;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::services::rate_limit::parse_duration;
use crate::utils::atomic_write::write_atomically;
use crate::utils::time::parse_rfc3339_ms;

/// The file in the store directory.
pub const QUOTA_FILE: &str = "quota.json";
/// A wait shorter than this is slept instead of failed (token bucket smoothing).
pub const SMOOTH_MAX: Duration = Duration::from_secs(3);
/// The model name of a window that covers every model of the key.
pub const ALL_MODELS: &str = "*";
/// How long a limit with no reset information stays cooled.
const DEFAULT_RESET: Duration = Duration::from_mins(1);
/// How long an out-of-credits window with no reset information stays cooled.
const CREDIT_RESET: Duration = Duration::from_hours(6);
/// Windows are written at most this often while nothing is exhausted.
const SAVE_EVERY_MS: u64 = 5_000;

/// How sure the hub is about a window.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Confidence {
    /// The provider documents the number or an endpoint reports it.
    Published,
    /// Read from response headers.
    Header,
    /// Inferred from an error.
    Inferred,
    Unknown,
}

/// What a window counts.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Unit {
    Requests,
    Tokens,
    Credits,
}

/// One limit of one (profile, key, model).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Window {
    pub unit: Unit,
    /// `minute`, `day`, `month`, `balance` or `unknown`.
    pub period: String,
    pub limit: Option<u64>,
    pub used: Option<u64>,
    pub remaining: Option<u64>,
    pub resets_at_ms: Option<u64>,
    pub confidence: Confidence,
    pub observed_ms: u64,
}

impl Window {
    fn new(unit: Unit, window: &str, confidence: Confidence, now_ms: u64) -> Self {
        Self {
            unit,
            period: window.to_owned(),
            limit: None,
            used: None,
            remaining: None,
            resets_at_ms: None,
            confidence,
            observed_ms: now_ms,
        }
    }

    /// Whether `need` of this window's unit does not fit before the reset.
    fn blocks(&self, need: u64, now_ms: u64) -> Option<u64> {
        let reset = self.resets_at_ms.filter(|at| *at > now_ms)?;
        let left = self.remaining?;
        (left < need).then_some(reset)
    }
}

/// A window parsed from an error body, left in the request state for the attempt loop.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct QuotaNote(pub Window);

/// What the router does with a model before it sends.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Verdict {
    Go,
    /// Sleep this long, then send.
    Smooth(Duration),
    /// Skip the model until `until_ms`. `None` when the request itself is too large.
    Skip {
        until_ms: Option<u64>,
        reason: String,
    },
}

/// Parses every window the headers of one reply carry.
#[must_use]
pub fn parse_headers(headers: &HeaderMap, now_ms: u64) -> Vec<Window> {
    let text = |name: &str| {
        headers
            .get(name)
            .and_then(|v| v.to_str().ok())
            .map(str::trim)
    };
    let num = |name: &str| text(name).and_then(|v| v.parse::<f64>().ok()).map(f64_u64);
    let mut out = Vec::new();
    for (suffix, unit) in [("requests", Unit::Requests), ("tokens", Unit::Tokens)] {
        let (limit, left) = (
            num(&format!("x-ratelimit-limit-{suffix}")),
            num(&format!("x-ratelimit-remaining-{suffix}")),
        );
        if limit.is_none() && left.is_none() {
            continue;
        }
        let reset = text(&format!("x-ratelimit-reset-{suffix}")).and_then(parse_duration);
        out.push(header_window(unit, limit, left, reset, now_ms));
    }
    for (name, unit) in [
        ("requests", Unit::Requests),
        ("tokens", Unit::Tokens),
        ("input-tokens", Unit::Tokens),
    ] {
        let (limit, left) = (
            num(&format!("anthropic-ratelimit-{name}-limit")),
            num(&format!("anthropic-ratelimit-{name}-remaining")),
        );
        if limit.is_none() && left.is_none() {
            continue;
        }
        let reset = text(&format!("anthropic-ratelimit-{name}-reset"))
            .and_then(parse_rfc3339_ms)
            .map(|at| Duration::from_millis(u64::try_from(at).unwrap_or(0).saturating_sub(now_ms)));
        out.push(header_window(unit, limit, left, reset, now_ms));
    }
    if out.is_empty() {
        for prefix in ["ratelimit-", "x-ratelimit-"] {
            let (limit, left) = (
                num(&format!("{prefix}limit")),
                num(&format!("{prefix}remaining")),
            );
            if limit.is_none() && left.is_none() {
                continue;
            }
            let mut window = header_window(Unit::Requests, limit, left, None, now_ms);
            window.resets_at_ms = text(&format!("{prefix}reset"))
                .and_then(|v| v.parse::<f64>().ok())
                .map(|raw| absolute_reset(raw, now_ms));
            out.push(window);
            break;
        }
    }
    out
}

/// An `x-ratelimit-reset` value is seconds from now, an epoch in seconds, or an epoch in ms.
fn absolute_reset(raw: f64, now_ms: u64) -> u64 {
    if raw > 1e11 {
        f64_u64(raw)
    } else if raw > 1e9 {
        f64_u64(raw * 1_000.0)
    } else {
        now_ms.saturating_add(f64_u64(raw * 1_000.0))
    }
}

fn f64_u64(value: f64) -> u64 {
    if value.is_finite() && value >= 0.0 {
        #[allow(
            clippy::cast_possible_truncation,
            clippy::cast_sign_loss,
            reason = "guarded: finite and not negative"
        )]
        let n = value as u64;
        n
    } else {
        0
    }
}

fn header_window(
    unit: Unit,
    limit: Option<u64>,
    left: Option<u64>,
    reset: Option<Duration>,
    now_ms: u64,
) -> Window {
    let label = match reset {
        Some(wait) if wait > Duration::from_hours(1) => "day",
        Some(_) => "minute",
        None => "unknown",
    };
    let mut window = Window::new(unit, label, Confidence::Header, now_ms);
    window.limit = limit;
    window.remaining = left;
    window.used = limit.zip(left).map(|(l, r)| l.saturating_sub(r));
    window.resets_at_ms = reset.map(|wait| now_ms + u64::try_from(wait.as_millis()).unwrap_or(0));
    window
}

/// Parses what a 402, 413 or 429 body says about the limit. `None` for any other status.
/// `reset_hint` is the wait the headers gave, when they did.
#[allow(
    clippy::too_many_lines,
    clippy::assigning_clones,
    reason = "one branch per provider error shape"
)]
#[must_use]
pub fn parse_error_body(
    status: u16,
    body: &Value,
    reset_hint: Option<Duration>,
    now_ms: u64,
) -> Option<Window> {
    if !matches!(status, 402 | 413 | 429) {
        return None;
    }
    let message = body
        .pointer("/error/message")
        .or_else(|| body.pointer("/message"))
        .and_then(Value::as_str)
        .unwrap_or_default();
    let lower = message.to_ascii_lowercase();
    let code = body
        .pointer("/error/code")
        .or_else(|| body.pointer("/code"))
        .map(|c| c.as_str().map_or_else(|| c.to_string(), str::to_owned))
        .unwrap_or_default();
    let at = |wait: Duration| now_ms + u64::try_from(wait.as_millis()).unwrap_or(0);
    let mut window = Window::new(Unit::Requests, "unknown", Confidence::Inferred, now_ms);
    window.remaining = Some(0);

    // Gemini: RetryInfo and QuotaFailure.
    let details = body
        .pointer("/error/details")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or_default();
    let retry = details
        .iter()
        .find_map(|d| d.get("retryDelay").and_then(Value::as_str))
        .and_then(parse_duration);
    let violation = details
        .iter()
        .filter_map(|d| d.get("violations").and_then(Value::as_array))
        .flatten()
        .find_map(|v| v.get("quotaId").and_then(Value::as_str));
    if retry.is_some() || violation.is_some() {
        let id = violation.unwrap_or_default().to_ascii_lowercase();
        window.unit = if id.contains("token") {
            Unit::Tokens
        } else {
            Unit::Requests
        };
        window.period = if id.contains("perday") {
            "day"
        } else if id.contains("perminute") {
            "minute"
        } else {
            "unknown"
        }
        .to_owned();
        window.resets_at_ms = Some(at(retry.or(reset_hint).unwrap_or(DEFAULT_RESET)));
        return Some(window);
    }
    // Groq: "... tokens per minute (TPM): Limit 6000, Used 5990, Requested 100. ... in 1.5s".
    if let Some(limit) = number_after(&lower, "limit ") {
        window.limit = Some(limit);
        window.used = number_after(&lower, "used ");
        let requested = number_after(&lower, "requested ");
        window.unit = if lower.contains("token") {
            Unit::Tokens
        } else {
            Unit::Requests
        };
        window.period =
            if lower.contains("per day") || lower.contains("(rpd)") || lower.contains("(tpd)") {
                "day"
            } else {
                "minute"
            }
            .to_owned();
        if status == 413 {
            window.remaining = None;
            window.resets_at_ms = None;
            window.used = requested;
            return Some(window);
        }
        window.remaining = window.used.map(|used| limit.saturating_sub(used));
        let wait = lower
            .split_once("try again in ")
            .and_then(|(_, rest)| rest.split_whitespace().next())
            .map(|t| t.trim_end_matches(['.', ',']))
            .and_then(parse_duration)
            .or(reset_hint)
            .unwrap_or(DEFAULT_RESET);
        window.resets_at_ms = Some(at(wait));
        return Some(window);
    }
    if status == 413 {
        window.unit = Unit::Tokens;
        window.remaining = None;
        return Some(window);
    }
    // Z.ai: 1113 means no balance or resource package, 1302 and 1305 are short rate limits.
    if matches!(code.as_str(), "1113" | "1309" | "1310") || status == 402 {
        window.unit = Unit::Credits;
        window.period = "balance".to_owned();
        window.resets_at_ms = Some(at(reset_hint.unwrap_or(CREDIT_RESET)));
        return Some(window);
    }
    // Cohere trial key: "limited to 20 API calls / minute" and "1000 API calls / month".
    if lower.contains("trial key") {
        let per_month = lower.contains("/ month") || lower.contains("per month");
        window.period = if per_month { "month" } else { "minute" }.to_owned();
        window.limit = number_after(&lower, "limited to ");
        window.confidence = Confidence::Inferred;
        let wait = if per_month {
            Duration::from_hours(24)
        } else {
            reset_hint.unwrap_or(DEFAULT_RESET)
        };
        window.resets_at_ms = Some(at(wait));
        return Some(window);
    }
    // OpenRouter: the reset is in metadata.headers, e.g. `free-models-per-day`.
    if let Some(reset) = body
        .pointer("/error/metadata/headers/X-RateLimit-Reset")
        .and_then(|v| {
            v.as_str()
                .map(str::to_owned)
                .or_else(|| v.as_u64().map(|n| n.to_string()))
        })
        .and_then(|v| v.parse::<f64>().ok())
    {
        window.period = if lower.contains("per-day") || lower.contains("per day") {
            "day"
        } else {
            "minute"
        }
        .to_owned();
        window.limit = body
            .pointer("/error/metadata/headers/X-RateLimit-Limit")
            .and_then(Value::as_str)
            .and_then(|v| v.parse().ok());
        window.resets_at_ms = Some(absolute_reset(reset, now_ms));
        return Some(window);
    }
    // Anything else: the header wait, else the published NVIDIA 40 rpm window, else a minute.
    window.period = "minute".to_owned();
    window.resets_at_ms = Some(at(reset_hint.unwrap_or(DEFAULT_RESET)));
    Some(window)
}

/// The first whole number after `marker`.
fn number_after(text: &str, marker: &str) -> Option<u64> {
    text.match_indices(marker).find_map(|(at, _)| {
        let digits: String = text[at + marker.len()..]
            .trim_start()
            .chars()
            .take_while(char::is_ascii_digit)
            .collect();
        digits.parse().ok()
    })
}

/// Reads the `/api/v1/key` body of `OpenRouter`: credit limit, use, and the rate limit.
#[must_use]
pub fn parse_openrouter_key(body: &Value, now_ms: u64) -> Vec<Window> {
    let data = body.get("data").unwrap_or(body);
    let mut out = Vec::new();
    let usage = data.get("usage").and_then(Value::as_f64);
    let limit = data.get("limit").and_then(Value::as_f64);
    if usage.is_some() || limit.is_some() {
        let mut credits = Window::new(Unit::Credits, "balance", Confidence::Published, now_ms);
        // Credits in thousandths of a dollar, so the whole number keeps the cents.
        credits.limit = limit.map(|v| f64_u64(v * 1_000.0));
        credits.used = usage.map(|v| f64_u64(v * 1_000.0));
        credits.remaining = data
            .get("limit_remaining")
            .and_then(Value::as_f64)
            .map(|v| f64_u64(v * 1_000.0))
            .or_else(|| {
                credits
                    .limit
                    .zip(credits.used)
                    .map(|(l, u)| l.saturating_sub(u))
            });
        out.push(credits);
    }
    if let Some(rate) = data.get("rate_limit")
        && let Some(requests) = rate.get("requests").and_then(Value::as_u64)
    {
        let mut window = Window::new(Unit::Requests, "minute", Confidence::Published, now_ms);
        window.limit = Some(requests);
        out.push(window);
    }
    if data.get("is_free_tier").and_then(Value::as_bool) == Some(true) {
        let mut day = Window::new(Unit::Requests, "day", Confidence::Published, now_ms);
        day.limit = Some(50);
        out.push(day);
    }
    out
}

/// A skipped chain entry: id, when it comes back (`None`: never for this request), why.
pub type Skipped = (String, Option<u64>, String);

type Key = (String, usize, String);

/// Key slot of a test limit. A test limit covers every key of the profile, so one request counts
/// once and no other key keeps the model open.
const TEST_KEY: usize = usize::MAX;

/// A model name without the `models/` prefix Gemini lists carry, so a test limit matches both forms.
fn bare(model: &str) -> &str {
    model.strip_prefix("models/").unwrap_or(model)
}

/// The windows per (profile, key index, model), saved across restarts.
#[derive(Debug)]
pub struct QuotaStore {
    path: Option<PathBuf>,
    windows: Mutex<HashMap<Key, Vec<Window>>>,
    last_key: Mutex<HashMap<String, usize>>,
    saved_ms: Mutex<u64>,
    /// A test limit: windows are capped to this many requests per minute, for live proofs.
    test_limit: Mutex<HashMap<String, u64>>,
}

impl QuotaStore {
    /// Reads the saved windows. A missing file is an empty store.
    ///
    /// # Errors
    /// Returns a message when the file cannot be read or parsed.
    pub fn open(dir: &Path) -> Result<Self, String> {
        let path = dir.join(QUOTA_FILE);
        let rows: Vec<(String, usize, String, Vec<Window>)> = match std::fs::read(&path) {
            Ok(bytes) => {
                serde_json::from_slice(&bytes).map_err(|e| format!("{}: {e}", path.display()))?
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Vec::new(),
            Err(e) => return Err(format!("{}: {e}", path.display())),
        };
        let windows = rows
            .into_iter()
            .map(|(p, k, m, w)| ((p, k, m), w))
            .collect();
        Ok(Self {
            path: Some(path),
            windows: Mutex::new(windows),
            last_key: Mutex::default(),
            saved_ms: Mutex::new(0),
            test_limit: Mutex::default(),
        })
    }

    /// A store that is never saved.
    #[must_use]
    pub fn in_memory() -> Self {
        Self {
            path: None,
            windows: Mutex::default(),
            last_key: Mutex::default(),
            saved_ms: Mutex::new(0),
            test_limit: Mutex::default(),
        }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, HashMap<Key, Vec<Window>>> {
        self.windows.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Remembers which key served the profile last, for body observations that carry no key.
    pub fn note_key(&self, profile: &str, key: usize) {
        self.last_key
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(profile.to_owned(), key);
    }

    fn key_of(&self, profile: &str) -> usize {
        self.last_key
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get(profile)
            .copied()
            .unwrap_or(0)
    }

    /// Records the windows a reply's headers carry for (profile, key, model).
    pub fn observe_headers(
        &self,
        profile: &str,
        key: usize,
        model: &str,
        headers: &HeaderMap,
        now_ms: u64,
    ) {
        self.note_key(profile, key);
        let windows = parse_headers(headers, now_ms);
        if windows.is_empty() {
            return;
        }
        self.merge(profile, key, model, windows, now_ms);
    }

    #[cfg(test)]
    /// Records what a 402, 413 or 429 reply says. Uses the key that served the profile last.
    pub fn observe_error(
        &self,
        profile: &str,
        model: &str,
        status: u16,
        headers: &HeaderMap,
        body: Option<&Value>,
        now_ms: u64,
    ) {
        let hint =
            crate::services::rate_limit::reset_after(headers, i64::try_from(now_ms).unwrap_or(0))
                .map(|(wait, _)| wait);
        let empty = json!({});
        let Some(window) = parse_error_body(status, body.unwrap_or(&empty), hint, now_ms) else {
            return;
        };
        let key = self.key_of(profile);
        self.merge(profile, key, model, vec![window], now_ms);
    }

    /// Records a window an extension parsed from an error body. Uses the key that served last.
    pub fn observe_window(&self, profile: &str, model: &str, window: Window, now_ms: u64) {
        let key = self.key_of(profile);
        self.observe_window_for_key(profile, key, model, window, now_ms);
    }

    /// Records a window an extension parsed from an error body against the key that served the attempt.
    pub fn observe_window_for_key(
        &self,
        profile: &str,
        key: usize,
        model: &str,
        window: Window,
        now_ms: u64,
    ) {
        self.merge(profile, key, model, vec![window], now_ms);
    }

    /// Replaces windows that a provider endpoint reports for the whole key.
    pub fn observe_poll(&self, profile: &str, key: usize, windows: Vec<Window>, now_ms: u64) {
        self.merge(profile, key, ALL_MODELS, windows, now_ms);
    }

    fn merge(&self, profile: &str, key: usize, model: &str, windows: Vec<Window>, now_ms: u64) {
        let exhausted = windows.iter().any(|w| w.remaining == Some(0));
        {
            let mut all = self.lock();
            let slot = all
                .entry((profile.to_owned(), key, model.to_owned()))
                .or_default();
            for new in windows {
                match slot
                    .iter_mut()
                    .find(|old| old.unit == new.unit && old.period == new.period)
                {
                    Some(old) => {
                        let keep = (new.limit.is_none()).then_some(old.limit).flatten();
                        let published = old.confidence == Confidence::Published
                            && new.confidence != Confidence::Published;
                        let limit_before = old.limit;
                        *old = new;
                        old.limit = old.limit.or(keep).or(limit_before);
                        if published && old.limit.is_some() {
                            old.confidence = Confidence::Published;
                        }
                    }
                    None => slot.push(new),
                }
            }
        }
        self.save(now_ms, exhausted);
    }

    fn save(&self, now_ms: u64, force: bool) {
        let Some(path) = &self.path else { return };
        {
            let mut saved = self.saved_ms.lock().unwrap_or_else(PoisonError::into_inner);
            if !force && now_ms.saturating_sub(*saved) < SAVE_EVERY_MS {
                return;
            }
            *saved = now_ms;
        }
        let rows: Vec<(String, usize, String, Vec<Window>)> = self
            .lock()
            .iter()
            .map(|((p, k, m), w)| (p.clone(), *k, m.clone(), w.clone()))
            .collect();
        if let Ok(bytes) = serde_json::to_vec(&rows) {
            let _ = write_atomically(path, &bytes);
        }
    }

    /// Caps a profile to `per_minute` requests a minute. For live proofs, never a default.
    pub fn set_test_limit(&self, profile: &str, model: &str, per_minute: Option<u64>) {
        let mut limits = self
            .test_limit
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let name = format!("{profile}|{}", bare(model));
        match per_minute {
            Some(n) => limits.insert(name, n),
            None => limits.remove(&name),
        };
    }

    /// Counts one sent request against a test limit. Returns whether the limit is now used up.
    pub fn count_test_request(&self, profile: &str, model: &str, now_ms: u64) -> bool {
        let limit = self
            .test_limit
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get(&format!("{profile}|{}", bare(model)))
            .copied();
        let Some(limit) = limit else { return false };
        let mut all = self.lock();
        let slot = all
            .entry((profile.to_owned(), TEST_KEY, bare(model).to_owned()))
            .or_default();
        let pos = slot
            .iter()
            .position(|w| w.unit == Unit::Requests && w.period == "test");
        let window = match pos {
            Some(i) if slot[i].resets_at_ms.is_some_and(|at| at > now_ms) => &mut slot[i],
            Some(i) => {
                slot.remove(i);
                slot.push(Self::test_window(limit, now_ms));
                slot.last_mut().unwrap_or_else(|| unreachable!())
            }
            None => {
                slot.push(Self::test_window(limit, now_ms));
                slot.last_mut().unwrap_or_else(|| unreachable!())
            }
        };
        window.remaining = Some(window.remaining.unwrap_or(limit).saturating_sub(1));
        window.used = Some(limit - window.remaining.unwrap_or(0));
        window.remaining == Some(0)
    }

    fn test_window(limit: u64, now_ms: u64) -> Window {
        let mut w = Window::new(Unit::Requests, "test", Confidence::Published, now_ms);
        w.limit = Some(limit);
        w.remaining = Some(limit);
        w.used = Some(0);
        w.resets_at_ms = Some(now_ms + 60_000);
        w
    }

    /// What the router does with `model` of `profile` for a request of about `est_tokens`.
    /// Looks at the first `keys` keys. The model is skipped only when every key is blocked.
    #[must_use]
    pub fn verdict(
        &self,
        profile: &str,
        model: &str,
        keys: usize,
        est_tokens: u64,
        now_ms: u64,
    ) -> Verdict {
        self.verdict_with_key(profile, model, keys, 0, est_tokens, now_ms)
            .0
    }

    /// Like [`QuotaStore::verdict`], and names the first key that has capacity when the verdict is
    /// `Go`. Keys are tried in order from `first_key`, wrapping around.
    #[must_use]
    pub fn verdict_with_key(
        &self,
        profile: &str,
        model: &str,
        keys: usize,
        first_key: usize,
        est_tokens: u64,
        now_ms: u64,
    ) -> (Verdict, Option<usize>) {
        let all = self.lock();
        let test_block = all
            .get(&(profile.to_owned(), TEST_KEY, bare(model).to_owned()))
            .and_then(|windows| windows.iter().filter_map(|w| w.blocks(1, now_ms)).max());
        let mut soonest: Option<u64> = None;
        let key_count = keys.max(1);
        for step in 0..key_count {
            let key = (first_key + step) % key_count;
            let mut key_block: Option<u64> = test_block;
            for scope in [model, ALL_MODELS] {
                let Some(windows) = all.get(&(profile.to_owned(), key, scope.to_owned())) else {
                    continue;
                };
                if let Some(limit) = windows
                    .iter()
                    .filter(|w| w.unit == Unit::Tokens)
                    .filter_map(|w| {
                        w.limit
                            .filter(|_| w.remaining.is_none() && w.resets_at_ms.is_none())
                    })
                    .min()
                    && est_tokens > limit
                {
                    return (
                        Verdict::Skip {
                            until_ms: None,
                            reason: format!(
                                "request about {est_tokens} tokens is over the {limit} limit"
                            ),
                        },
                        None,
                    );
                }
                for window in windows {
                    let need = if window.unit == Unit::Tokens {
                        est_tokens.max(1)
                    } else {
                        1
                    };
                    if let Some(reset) = window.blocks(need, now_ms) {
                        key_block = key_block.max(Some(reset));
                    }
                }
            }
            match key_block {
                None => return (Verdict::Go, Some(key)),
                Some(reset) => soonest = Some(soonest.map_or(reset, |s| s.min(reset))),
            }
        }
        let until = soonest.unwrap_or(now_ms);
        let wait = Duration::from_millis(until.saturating_sub(now_ms));
        let verdict = if wait <= SMOOTH_MAX {
            Verdict::Smooth(wait)
        } else {
            Verdict::Skip {
                until_ms: Some(until),
                reason: format!("quota used up, resets in {} s", wait.as_secs()),
            }
        };
        (verdict, None)
    }

    /// Splits a chain of (profile, model) into the entries that may be sent now, in order, and the
    /// ones skipped with the reason. `keys_of` gives the key count of a profile.
    #[must_use]
    pub fn filter_chain(
        &self,
        chain: Vec<String>,
        keys_of: impl Fn(&str) -> usize,
        est_tokens: u64,
        now_ms: u64,
    ) -> (Vec<String>, Vec<Skipped>) {
        let (mut kept, mut skipped) = (Vec::new(), Vec::new());
        for id in chain {
            let (profile, model) = id.split_once('/').unwrap_or((id.as_str(), ""));
            match self.verdict(profile, model, keys_of(profile), est_tokens, now_ms) {
                Verdict::Skip { until_ms, reason } => skipped.push((id.clone(), until_ms, reason)),
                _ => kept.push(id.clone()),
            }
        }
        (kept, skipped)
    }

    /// Every window, for `GET /api/free/status`: one row per (profile, key, model).
    #[must_use]
    pub fn report(&self, now_ms: u64) -> Vec<Value> {
        let all = self.lock();
        let mut rows: Vec<Value> = all
            .iter()
            .map(|((profile, key, model), windows)| {
                json!({
                    "profile": profile,
                    "key": if *key == TEST_KEY { 0 } else { key + 1 },
                    "model": model,
                    "windows": windows.iter().map(|w| {
                        let mut row = serde_json::to_value(w).unwrap_or_default();
                        row["resets_in_s"] = json!(w.resets_at_ms.map(|at| at.saturating_sub(now_ms) / 1000));
                        row["blocked"] = json!(w.blocks(1, now_ms).is_some());
                        row
                    }).collect::<Vec<_>>(),
                })
            })
            .collect();
        rows.sort_by_key(ToString::to_string);
        rows
    }
}

#[cfg(test)]
mod tests {
    use axum::http::{HeaderName, HeaderValue};

    use super::*;

    const NOW: u64 = 1_800_000_000_000;

    fn headers(pairs: &[(&str, &str)]) -> HeaderMap {
        let mut map = HeaderMap::new();
        for (name, value) in pairs {
            map.insert(
                HeaderName::from_bytes(name.as_bytes()).unwrap(),
                HeaderValue::from_str(value).unwrap(),
            );
        }
        map
    }

    #[test]
    fn groq_headers_give_request_and_token_windows() {
        let map = headers(&[
            ("x-ratelimit-limit-requests", "14400"),
            ("x-ratelimit-remaining-requests", "14370"),
            ("x-ratelimit-reset-requests", "2m59.56s"),
            ("x-ratelimit-limit-tokens", "6000"),
            ("x-ratelimit-remaining-tokens", "5997"),
            ("x-ratelimit-reset-tokens", "7.66s"),
        ]);
        let windows = parse_headers(&map, NOW);
        assert_eq!(windows.len(), 2);
        assert_eq!(windows[0].unit, Unit::Requests);
        assert_eq!(windows[0].limit, Some(14400));
        assert_eq!(windows[0].used, Some(30));
        assert_eq!(windows[1].remaining, Some(5997));
        assert_eq!(windows[1].resets_at_ms, Some(NOW + 7_660));
        assert_eq!(windows[1].confidence, Confidence::Header);
    }

    #[test]
    fn anthropic_headers_use_rfc3339_resets() {
        let map = headers(&[
            ("anthropic-ratelimit-requests-limit", "50"),
            ("anthropic-ratelimit-requests-remaining", "49"),
            ("anthropic-ratelimit-requests-reset", "2026-12-15T10:00:30Z"),
        ]);
        let at = parse_rfc3339_ms("2026-12-15T10:00:30Z")
            .unwrap()
            .cast_unsigned();
        let windows = parse_headers(&map, at - 30_000);
        assert_eq!(windows[0].resets_at_ms, Some(at));
        assert_eq!(windows[0].remaining, Some(49));
    }

    #[test]
    fn plain_ratelimit_headers_read_seconds_and_epochs() {
        let secs = parse_headers(
            &headers(&[
                ("ratelimit-limit", "40"),
                ("ratelimit-remaining", "0"),
                ("ratelimit-reset", "30"),
            ]),
            NOW,
        );
        assert_eq!(secs[0].resets_at_ms, Some(NOW + 30_000));
        let epoch_ms = parse_headers(
            &headers(&[
                ("x-ratelimit-limit", "20"),
                ("x-ratelimit-remaining", "19"),
                ("x-ratelimit-reset", "1800000060000"),
            ]),
            NOW,
        );
        assert_eq!(epoch_ms[0].resets_at_ms, Some(1_800_000_060_000));
        assert!(parse_headers(&HeaderMap::new(), NOW).is_empty());
    }

    #[test]
    fn gemini_body_reads_the_retry_delay_and_the_day_window() {
        let body = json!({"error": {"code": 429, "message": "quota", "details": [
            {"@type": "type.googleapis.com/google.rpc.QuotaFailure", "violations": [
                {"quotaMetric": "generativelanguage.googleapis.com/generate_content_free_tier_requests",
                 "quotaId": "GenerateRequestsPerDayPerProjectPerModel-FreeTier"}]},
            {"@type": "type.googleapis.com/google.rpc.RetryInfo", "retryDelay": "36s"}]}});
        let window = parse_error_body(429, &body, None, NOW).unwrap();
        assert_eq!(
            (window.unit, window.period.as_str()),
            (Unit::Requests, "day")
        );
        assert_eq!(window.resets_at_ms, Some(NOW + 36_000));
        assert_eq!(window.remaining, Some(0));
        assert_eq!(window.confidence, Confidence::Inferred);
    }

    #[test]
    fn groq_tokens_per_minute_body_gives_limit_used_and_wait() {
        let body = json!({"error": {"message": "Rate limit reached for model `x` in organization `o` service tier `on_demand` on tokens per minute (TPM): Limit 6000, Used 5990, Requested 100. Please try again in 1.5s.", "code": "rate_limit_exceeded"}});
        let window = parse_error_body(429, &body, None, NOW).unwrap();
        assert_eq!(window.unit, Unit::Tokens);
        assert_eq!(
            (window.limit, window.used, window.remaining),
            (Some(6000), Some(5990), Some(10))
        );
        assert_eq!(window.resets_at_ms, Some(NOW + 1_500));
    }

    #[test]
    fn a_413_keeps_the_limit_without_a_reset() {
        let body = json!({"error": {"message": "Request too large for model on tokens per minute (TPM): Limit 6000, Requested 9000."}});
        let window = parse_error_body(413, &body, None, NOW).unwrap();
        assert_eq!(
            (window.limit, window.remaining, window.resets_at_ms),
            (Some(6000), None, None)
        );
    }

    #[test]
    fn zai_codes_split_balance_from_short_limits() {
        let balance = json!({"error": {"code": "1113", "message": "Insufficient balance or no resource package."}});
        let w = parse_error_body(429, &balance, None, NOW).unwrap();
        assert_eq!(w.unit, Unit::Credits);
        assert_eq!(w.resets_at_ms, Some(NOW + 6 * 3_600_000));
        let busy = json!({"error": {"code": "1305", "message": "Too many requests"}});
        let w = parse_error_body(429, &busy, Some(Duration::from_secs(20)), NOW).unwrap();
        assert_eq!(
            (w.unit, w.resets_at_ms),
            (Unit::Requests, Some(NOW + 20_000))
        );
    }

    #[test]
    fn cohere_trial_counters_read_the_limit_and_window() {
        let body = json!({"message": "You are using a Trial key, which is limited to 20 API calls / minute. You can continue to use the Trial key for free or upgrade to a Production key"});
        let w = parse_error_body(429, &body, None, NOW).unwrap();
        assert_eq!((w.limit, w.period.as_str()), (Some(20), "minute"));
        let month = json!({"message": "Trial key is limited to 1000 API calls / month."});
        let w = parse_error_body(429, &month, None, NOW).unwrap();
        assert_eq!((w.limit, w.period.as_str()), (Some(1000), "month"));
    }

    #[test]
    fn openrouter_body_uses_the_reset_header_copy() {
        let body = json!({"error": {"message": "Rate limit exceeded: free-models-per-day", "metadata": {"headers": {"X-RateLimit-Limit": "50", "X-RateLimit-Reset": "1800003600000"}}}});
        let w = parse_error_body(429, &body, None, NOW).unwrap();
        assert_eq!((w.period.as_str(), w.limit), ("day", Some(50)));
        assert_eq!(w.resets_at_ms, Some(1_800_003_600_000));
    }

    #[test]
    fn a_bare_429_uses_retry_after_then_a_minute_and_other_statuses_are_ignored() {
        let w = parse_error_body(429, &json!({}), Some(Duration::from_secs(12)), NOW).unwrap();
        assert_eq!(w.resets_at_ms, Some(NOW + 12_000));
        let w = parse_error_body(429, &json!({}), None, NOW).unwrap();
        assert_eq!(w.resets_at_ms, Some(NOW + 60_000));
        assert!(parse_error_body(500, &json!({}), None, NOW).is_none());
    }

    #[test]
    fn openrouter_key_poll_reports_credits_and_free_tier() {
        let body = json!({"data": {"label": "k", "limit": 10.0, "usage": 2.5, "limit_remaining": 7.5, "is_free_tier": true, "rate_limit": {"requests": 20, "interval": "10s"}}});
        let windows = parse_openrouter_key(&body, NOW);
        assert_eq!(windows.len(), 3);
        assert_eq!(
            (windows[0].unit, windows[0].remaining),
            (Unit::Credits, Some(7_500))
        );
        assert_eq!(windows[0].confidence, Confidence::Published);
        assert_eq!(windows[2].limit, Some(50));
    }

    fn exhausted_429(store: &QuotaStore, profile: &str, model: &str, wait_s: u64) {
        store.note_key(profile, 0);
        let body = json!({"error": {"details": [{"retryDelay": format!("{wait_s}s")}]}});
        store.observe_error(profile, model, 429, &HeaderMap::new(), Some(&body), NOW);
    }

    #[test]
    fn exhausting_one_model_leaves_the_sibling_model_open() {
        let store = QuotaStore::in_memory();
        exhausted_429(&store, "gemini", "gemini-3-flash", 600);
        assert!(matches!(
            store.verdict("gemini", "gemini-3-flash", 1, 100, NOW + 1_000),
            Verdict::Skip { .. }
        ));
        assert_eq!(
            store.verdict("gemini", "gemini-3-pro", 1, 100, NOW + 1_000),
            Verdict::Go
        );
        assert_eq!(
            store.verdict("gemini", "gemini-3-flash", 1, 100, NOW + 601_000),
            Verdict::Go
        );
    }

    #[test]
    fn a_second_key_keeps_the_model_open() {
        let store = QuotaStore::in_memory();
        exhausted_429(&store, "gemini", "m", 600);
        assert!(matches!(
            store.verdict("gemini", "m", 1, 1, NOW + 1),
            Verdict::Skip { .. }
        ));
        assert_eq!(store.verdict("gemini", "m", 2, 1, NOW + 1), Verdict::Go);
    }

    #[test]
    fn a_short_wait_is_smoothed_and_a_long_one_is_skipped() {
        let store = QuotaStore::in_memory();
        exhausted_429(&store, "groq", "m", 2);
        assert_eq!(
            store.verdict("groq", "m", 1, 1, NOW),
            Verdict::Smooth(Duration::from_secs(2))
        );
    }

    #[test]
    fn remaining_below_the_estimated_cost_skips_before_sending() {
        let store = QuotaStore::in_memory();
        let map = headers(&[
            ("x-ratelimit-limit-tokens", "6000"),
            ("x-ratelimit-remaining-tokens", "400"),
            ("x-ratelimit-reset-tokens", "20s"),
        ]);
        store.observe_headers("groq", 0, "m", &map, NOW);
        assert_eq!(store.verdict("groq", "m", 1, 300, NOW), Verdict::Go);
        match store.verdict("groq", "m", 1, 900, NOW) {
            Verdict::Skip { until_ms, .. } => assert_eq!(until_ms, Some(NOW + 20_000)),
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn a_request_over_the_known_token_limit_is_skipped_for_good() {
        let store = QuotaStore::in_memory();
        let body = json!({"error": {"message": "Request too large on tokens per minute (TPM): Limit 6000, Requested 9000."}});
        store.observe_error("groq", "m", 413, &HeaderMap::new(), Some(&body), NOW);
        assert!(matches!(
            store.verdict("groq", "m", 1, 9_000, NOW),
            Verdict::Skip { until_ms: None, .. }
        ));
        assert_eq!(store.verdict("groq", "m", 1, 500, NOW), Verdict::Go);
    }

    #[test]
    fn a_key_wide_window_blocks_every_model() {
        let store = QuotaStore::in_memory();
        let mut credits = Window::new(Unit::Requests, "day", Confidence::Published, NOW);
        credits.remaining = Some(0);
        credits.resets_at_ms = Some(NOW + 3_600_000);
        store.observe_poll("openrouter", 0, vec![credits], NOW);
        assert!(matches!(
            store.verdict("openrouter", "any", 1, 1, NOW),
            Verdict::Skip { .. }
        ));
    }

    #[test]
    fn a_published_limit_survives_a_header_update() {
        let store = QuotaStore::in_memory();
        let mut day = Window::new(Unit::Requests, "day", Confidence::Published, NOW);
        day.limit = Some(50);
        store.observe_poll("openrouter", 0, vec![day.clone()], NOW);
        let mut update = day;
        update.limit = None;
        update.confidence = Confidence::Header;
        update.remaining = Some(10);
        store.observe_poll("openrouter", 0, vec![update], NOW + 1);
        let rows = store.report(NOW + 1);
        assert_eq!(rows[0]["windows"][0]["limit"], 50);
        assert_eq!(rows[0]["windows"][0]["confidence"], "published");
    }

    #[test]
    fn windows_persist_across_a_restart_and_the_report_shows_the_reset() {
        let dir = tempfile::tempdir().unwrap();
        let store = QuotaStore::open(dir.path()).unwrap();
        exhausted_429(&store, "gemini", "m", 600);
        let again = QuotaStore::open(dir.path()).unwrap();
        let rows = again.report(NOW + 1_000);
        assert_eq!(rows[0]["model"], "m");
        assert_eq!(rows[0]["windows"][0]["resets_in_s"], 599);
        assert_eq!(rows[0]["windows"][0]["blocked"], true);
        assert!(matches!(
            again.verdict("gemini", "m", 1, 1, NOW + 1_000),
            Verdict::Skip { .. }
        ));
    }

    #[test]
    fn a_broken_file_is_an_error() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join(QUOTA_FILE), "{").unwrap();
        assert!(QuotaStore::open(dir.path()).is_err());
    }

    #[test]
    fn exhaustion_falls_to_the_same_provider_first_then_to_another_provider() {
        let store = QuotaStore::in_memory();
        let chain = || {
            ["gemini/flash", "gemini/pro", "groq/llama"]
                .map(String::from)
                .to_vec()
        };
        let first = store.filter_chain(chain(), |_| 1, 100, NOW).0;
        assert_eq!(first[0], "gemini/flash");
        exhausted_429(&store, "gemini", "flash", 600);
        let (kept, skipped) = store.filter_chain(chain(), |_| 1, 100, NOW + 1_000);
        assert_eq!(
            kept,
            ["gemini/pro", "groq/llama"],
            "same provider before another"
        );
        assert_eq!(skipped[0].0, "gemini/flash");
        assert_eq!(skipped[0].1, Some(NOW + 600_000));
        exhausted_429(&store, "gemini", "pro", 600);
        let (kept, skipped) = store.filter_chain(chain(), |_| 1, 100, NOW + 2_000);
        assert_eq!(kept, ["groq/llama"], "all gemini cooling: another provider");
        assert_eq!(skipped.len(), 2);
        let (kept, _) = store.filter_chain(chain(), |_| 1, 100, NOW + 601_000);
        assert_eq!(kept.len(), 3, "never before the reset, always after");
    }

    #[test]
    fn a_test_limit_runs_out_after_n_requests_and_comes_back() {
        let store = QuotaStore::in_memory();
        assert!(!store.count_test_request("gemini", "m", NOW));
        store.set_test_limit("gemini", "m", Some(2));
        assert!(!store.count_test_request("gemini", "m", NOW));
        assert!(store.count_test_request("gemini", "m", NOW + 1));
        assert!(matches!(
            store.verdict("gemini", "m", 1, 1, NOW + 2),
            Verdict::Skip { .. }
        ));
        assert_eq!(
            store.verdict("gemini", "m", 1, 1, NOW + 61_000),
            Verdict::Go
        );
        assert!(!store.count_test_request("gemini", "m", NOW + 61_000));
        store.set_test_limit("gemini", "m", None);
        assert!(!store.count_test_request("gemini", "m", NOW + 62_000));
    }

    #[test]
    fn a_test_limit_blocks_every_key_and_both_model_name_forms() {
        let store = QuotaStore::in_memory();
        store.set_test_limit("gemini", "gemini-x", Some(1));
        assert!(store.count_test_request("gemini", "models/gemini-x", NOW));
        for model in ["gemini-x", "models/gemini-x"] {
            assert!(
                matches!(
                    store.verdict("gemini", model, 5, 1, NOW + 1),
                    Verdict::Skip { .. }
                ),
                "{model}: a second key must not keep a capped model open"
            );
        }
        assert_eq!(store.verdict("gemini", "other", 5, 1, NOW + 1), Verdict::Go);
        assert_eq!(store.report(NOW)[0]["key"], 0);
    }

    #[test]
    fn go_names_the_key_with_capacity() {
        let store = QuotaStore::in_memory();
        store.note_key("gemini", 0);
        let body = json!({"error": {"details": [{"retryDelay": "600s"}]}});
        store.observe_error("gemini", "m", 429, &HeaderMap::new(), Some(&body), NOW);
        let (verdict, key) = store.verdict_with_key("gemini", "m", 2, 0, 1, NOW + 1);
        assert_eq!((verdict, key), (Verdict::Go, Some(1)));
        let (verdict, key) = store.verdict_with_key("gemini", "m", 3, 1, 1, NOW + 1);
        assert_eq!((verdict, key), (Verdict::Go, Some(1)));
        let (verdict, key) = store.verdict_with_key("gemini", "m", 1, 0, 1, NOW + 1);
        assert!(matches!(verdict, Verdict::Skip { .. }));
        assert_eq!(key, None);
    }

    #[test]
    fn a_delayed_429_lands_on_the_key_that_served_it() {
        let store = QuotaStore::in_memory();
        store.note_key("gemini", 1);
        let mut window = QuotaStore::test_window(1, NOW);
        window.remaining = Some(0);
        store.observe_window_for_key("gemini", 0, "m", window, NOW);
        let (verdict, key) = store.verdict_with_key("gemini", "m", 2, 0, 1, NOW + 1);
        assert_eq!((verdict, key), (Verdict::Go, Some(1)));
        assert!(matches!(
            store.verdict("gemini", "m", 1, 1, NOW + 1),
            Verdict::Skip { .. }
        ));
    }
}
