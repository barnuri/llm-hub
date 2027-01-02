//! Detects models whose prompt cache does not work. In memory only, no I/O.

use std::collections::HashMap;
use std::sync::{Mutex, MutexGuard, PoisonError};

use crate::schemas::model_context::strip_window_suffix;
use crate::schemas::notification::{
    Notification, NotificationKind, NotificationSeverity, NotificationStatus,
};
use crate::services::harness::is_keep_warm;
use crate::services::pricing::PricingBook;
use crate::services::stats::{RequestOutcome, uncached_input_for};
use crate::services::store::now_ms;

const WARM_GAP_MS: u64 = 5 * 60 * 1000;
const BROKEN_MS: u64 = 60 * 60 * 1000;
const MIN_PROMPT_TOKENS: u64 = 20_000;
const BAD_SAMPLES: usize = 5;
const MAX_WORKERS: usize = 10_000;

/// The last request of one worker, which the next one is compared with.
#[derive(Debug)]
struct Previous {
    model: String,
    ts_ms: u64,
    prompt_tokens: u64,
}

#[derive(Debug, Default)]
struct Model {
    /// The wasted USD of each bad sample in the current run.
    streak: Vec<f64>,
    mark: Option<Mark>,
}

#[derive(Debug)]
struct Mark {
    until_ms: u64,
    warned: bool,
    notification: Notification,
}

#[derive(Debug, Default)]
struct Tables {
    workers: HashMap<String, Previous>,
    models: HashMap<String, Model>,
}

/// Which `<profile>/<model>` keys report no cache reads although their price has one.
#[derive(Debug, Default)]
pub struct CacheHealth {
    tables: Mutex<Tables>,
}

impl CacheHealth {
    fn lock(&self) -> MutexGuard<'_, Tables> {
        self.tables.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// True while the mark of `model_key` is live.
    #[must_use]
    pub fn is_broken(&self, model_key: &str, now_ms: u64) -> bool {
        self.lock()
            .models
            .get(strip_window_suffix(model_key).0)
            .and_then(|model| model.mark.as_ref())
            .is_some_and(|mark| now_ms < mark.until_ms)
    }

    /// The notification of the live mark, once per mark, for a caller that warns about a use.
    #[must_use]
    pub fn take_warning(&self, model_key: &str, now_ms: u64) -> Option<Notification> {
        let mut tables = self.lock();
        let mark = tables
            .models
            .get_mut(strip_window_suffix(model_key).0)?
            .mark
            .as_mut()?;
        if now_ms >= mark.until_ms || mark.warned {
            return None;
        }
        mark.warned = true;
        Some(mark.notification.clone())
    }

    /// Reads one finished request. Returns the notification when it newly marks its model.
    /// `book` runs only for a request that is otherwise a sample.
    pub fn observe(
        &self,
        outcome: &RequestOutcome,
        book: impl FnOnce() -> PricingBook,
    ) -> Option<Notification> {
        if outcome.status >= 400 || is_keep_warm(outcome.client.as_deref()) {
            return None;
        }
        let worker = outcome.worker.as_deref().filter(|w| !w.is_empty())?;
        let model = strip_window_suffix(&outcome.model_key).0;
        let uncached = uncached_input_for(outcome);
        let prompt_tokens = uncached + outcome.cache_read_tokens;
        // Most request paths leave the time to the store, which stamps it later.
        let now = match outcome.ts_ms {
            0 => now_ms(),
            ts_ms => ts_ms,
        };
        let previous = self.remember(worker, model, now, prompt_tokens)?;
        if previous.model != model
            || now.saturating_sub(previous.ts_ms) > WARM_GAP_MS
            || prompt_tokens < MIN_PROMPT_TOKENS
            || prompt_tokens.saturating_mul(10) < previous.prompt_tokens.saturating_mul(7)
        {
            return None;
        }
        let rates = book()
            .price_card_for(&outcome.model_key)
            .rates_for_prompt(prompt_tokens);
        if rates.cache_read_per_1m <= 0.0 {
            return None;
        }
        let mut tables = self.lock();
        let entry = tables.models.entry(model.to_owned()).or_default();
        if outcome.cache_read_tokens.saturating_mul(2) >= prompt_tokens {
            *entry = Model::default();
            return None;
        }
        if entry.mark.as_ref().is_some_and(|mark| now < mark.until_ms) {
            return None;
        }
        let extra = (rates.input_per_1m - rates.cache_read_per_1m).max(0.0);
        entry
            .streak
            .push(f64::from(u32::try_from(uncached).unwrap_or(u32::MAX)) * extra / 1_000_000.0);
        if entry.streak.len() < BAD_SAMPLES {
            return None;
        }
        let wasted: f64 = entry.streak.drain(..).sum();
        let notification = notification(model, &outcome.profile, now, wasted);
        entry.mark = Some(Mark {
            until_ms: now.saturating_add(BROKEN_MS),
            warned: false,
            notification: notification.clone(),
        });
        drop(tables);
        tracing::error!(
            model,
            wasted_usd = wasted,
            "prompt cache is not working: {BAD_SAMPLES} warm turns in a row read less than half from the cache"
        );
        Some(notification)
    }

    /// Stores this request as the worker's last one and returns the one before it.
    fn remember(
        &self,
        worker: &str,
        model: &str,
        ts_ms: u64,
        prompt_tokens: u64,
    ) -> Option<Previous> {
        let mut tables = self.lock();
        if tables.workers.len() >= MAX_WORKERS {
            tables
                .workers
                .retain(|_, last| ts_ms.saturating_sub(last.ts_ms) <= WARM_GAP_MS);
        }
        tables.workers.insert(
            worker.to_owned(),
            Previous {
                model: model.to_owned(),
                ts_ms,
                prompt_tokens,
            },
        )
    }
}

fn notification(model: &str, profile: &str, now_ms: u64, wasted_usd: f64) -> Notification {
    let kind = NotificationKind::Advisory;
    // The id goes into URL paths, so a model name cannot add a path segment.
    let slug = model.replace(|c: char| !c.is_ascii_alphanumeric(), "-");
    Notification {
        id: format!("cache-broken-{slug}-{now_ms}"),
        kind,
        source: "cache".to_owned(),
        severity: NotificationSeverity::Critical,
        title: format!("Prompt cache is not working: {model}"),
        body: format!(
            "{BAD_SAMPLES} warm turns in a row read less than half of the prompt from the cache. \
             They cost about ${wasted_usd:.2} more than cached turns."
        ),
        profile: Some(profile.to_owned()),
        model: Some(model.to_owned()),
        rule: Some("cache_broken".to_owned()),
        diff: None,
        actions: Notification::default_actions(kind),
        status: NotificationStatus::Pending,
        created_ms: now_ms,
        updated_ms: now_ms,
        result: None,
        muted: false,
    }
}

#[cfg(test)]
impl CacheHealth {
    /// Marks `model_key` as five bad turns would.
    pub(crate) fn mark_broken(&self, model_key: &str, now_ms: u64) {
        let profile = model_key.split('/').next().unwrap_or_default();
        self.lock()
            .models
            .entry(model_key.to_owned())
            .or_default()
            .mark = Some(Mark {
            until_ms: now_ms + BROKEN_MS,
            warned: false,
            notification: notification(model_key, profile, now_ms, 0.0),
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::configs::TokenRates;

    const MODEL: &str = "demo/model";
    const MINUTE: u64 = 60_000;

    fn book(cache_read: f64) -> PricingBook {
        let mut book = PricingBook::default();
        book.by_model.insert(
            MODEL.to_owned(),
            TokenRates {
                input_per_1m: 10.0,
                output_per_1m: 20.0,
                cache_read_per_1m: cache_read,
                cache_write_per_1m: 10.0,
            },
        );
        book
    }

    fn turn(minute: u64, prompt: u64, cached: u64) -> RequestOutcome {
        RequestOutcome {
            profile: "demo".to_owned(),
            model_key: MODEL.to_owned(),
            status: 200,
            ts_ms: minute * MINUTE,
            tokens_in: prompt,
            cache_read_tokens: cached,
            uncached_input_tokens: Some(prompt - cached),
            worker: Some("worker".to_owned()),
            ..RequestOutcome::default()
        }
    }

    fn feed(health: &CacheHealth, outcomes: &[RequestOutcome]) -> Vec<Notification> {
        outcomes
            .iter()
            .filter_map(|outcome| health.observe(outcome, || book(1.0)))
            .collect()
    }

    /// One first turn, then `bad` uncached turns.
    fn bad_turns(bad: u64) -> Vec<RequestOutcome> {
        (0..=bad).map(|minute| turn(minute, 100_000, 0)).collect()
    }

    #[test]
    fn five_bad_samples_mark_the_model_once_and_four_do_not() {
        let health = CacheHealth::default();
        assert!(feed(&health, &bad_turns(4)).is_empty());
        assert!(!health.is_broken(MODEL, 4 * MINUTE));

        let sent = feed(&health, &[turn(5, 100_000, 0), turn(6, 100_000, 0)]);

        assert_eq!(sent.len(), 1);
        assert_eq!(sent[0].id, "cache-broken-demo-model-300000");
        assert_eq!(sent[0].source, "cache");
        assert_eq!(sent[0].severity, NotificationSeverity::Critical);
        assert_eq!(sent[0].model.as_deref(), Some(MODEL));
        assert!(sent[0].body.contains("$4.50"), "{}", sent[0].body);
        assert!(health.is_broken(MODEL, 6 * MINUTE));
        assert!(health.is_broken("demo/model[1m]", 6 * MINUTE));
    }

    #[test]
    fn a_good_sample_resets_the_run_and_clears_the_mark() {
        let health = CacheHealth::default();
        feed(&health, &bad_turns(4));
        feed(&health, &[turn(5, 100_000, 90_000)]);
        assert!(feed(&health, &[turn(6, 100_000, 0)]).is_empty());

        let more: Vec<_> = (7..11).map(|m| turn(m, 100_000, 0)).collect();
        assert_eq!(feed(&health, &more).len(), 1);
        feed(&health, &[turn(11, 100_000, 90_000)]);
        assert!(!health.is_broken(MODEL, 11 * MINUTE));
    }

    #[test]
    fn the_mark_expires_after_one_hour() {
        let health = CacheHealth::default();
        feed(&health, &bad_turns(5));

        assert!(health.is_broken(MODEL, 5 * MINUTE + BROKEN_MS - 1));
        assert!(!health.is_broken(MODEL, 5 * MINUTE + BROKEN_MS));
        assert!(health.take_warning(MODEL, 5 * MINUTE + BROKEN_MS).is_none());
    }

    #[test]
    fn the_warning_comes_once_per_mark_with_the_same_id() {
        let health = CacheHealth::default();
        assert!(health.take_warning(MODEL, 0).is_none());
        let sent = feed(&health, &bad_turns(5));

        let warning = health.take_warning(MODEL, 5 * MINUTE).unwrap();

        assert_eq!(warning.id, sent[0].id);
        assert!(health.take_warning(MODEL, 6 * MINUTE).is_none());
    }

    #[test]
    fn an_outcome_without_a_time_is_stamped_now() {
        let health = CacheHealth::default();
        let mut turns = bad_turns(5);
        for turn in &mut turns {
            turn.ts_ms = 0;
        }

        assert_eq!(feed(&health, &turns).len(), 1);

        assert!(health.is_broken(MODEL, now_ms()));
    }

    #[test]
    fn turns_that_are_not_samples_do_not_count() {
        let no_price = CacheHealth::default();
        assert!(
            bad_turns(8)
                .iter()
                .all(|o| no_price.observe(o, || book(0.0)).is_none())
        );

        let small: Vec<_> = (0..9).map(|m| turn(m, 19_999, 0)).collect();
        let idle: Vec<_> = (0..9).map(|m| turn(m * 6, 100_000, 0)).collect();
        let shrank: Vec<_> = (0..6u32)
            .map(|m| turn(m.into(), 100_000_000 >> (m * 2), 0))
            .collect();
        let switched: Vec<_> = (0..12)
            .map(|m| {
                let mut o = turn(m, 100_000, 0);
                if m % 2 == 1 {
                    o.model_key = "demo/other".to_owned();
                }
                o
            })
            .collect();
        let changed = |change: fn(&mut RequestOutcome)| {
            let mut turns = bad_turns(8);
            turns.iter_mut().for_each(change);
            turns
        };
        for turns in [
            small,
            idle,
            shrank,
            switched,
            changed(|o| o.status = 429),
            changed(|o| o.client = Some(crate::consts::KEEP_WARM_CLIENT.to_owned())),
            changed(|o| o.worker = None),
        ] {
            let health = CacheHealth::default();
            assert!(feed(&health, &turns).is_empty(), "{:?}", turns[1]);
            assert!(!health.is_broken(MODEL, MINUTE));
        }
    }
}
