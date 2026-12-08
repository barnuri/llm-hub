//! Today's quota spend against an even daily share of what is left until the quota resets.

use crate::dependencies::state::AppState;
use crate::schemas::daily_budget::DailyBudget;
use crate::services::profile_usage::{ProfileUsage, ProfileUsageQuota};
use crate::services::quota_snapshots::QuotaSnapshots;
use crate::utils::time::{parse_rfc3339_ms, utc_iso8601};

/// Builds the [`DailyBudget`] of a profile's dollar quota.
#[derive(Debug)]
pub struct DailyBudgets;

impl DailyBudgets {
    const DAY_MS: u64 = 86_400_000;
    const UTC_DAY_CHARS: usize = "2026-11-10".len();
    const CENTS_PER_USD: f64 = 100.0;

    /// The daily budget of `usage`'s first quota with dollar amounts and a reset date. The stored
    /// reading that starts the UTC day gives today's spend; without a store that spend is `None`.
    pub async fn for_usage(
        state: &AppState,
        profile: &str,
        usage: &ProfileUsage,
        now_ms: u64,
    ) -> Option<DailyBudget> {
        let quota = usage.quotas.iter().find(|quota| {
            quota.used_usd.is_some() && quota.limit_usd.is_some() && quota.reset_date.is_some()
        })?;
        let baseline_used_usd = Self::baseline_used_usd(state, profile, &quota.id, now_ms).await;
        Self::compute(quota, baseline_used_usd, now_ms)
    }

    async fn baseline_used_usd(
        state: &AppState,
        profile: &str,
        quota: &str,
        now_ms: u64,
    ) -> Option<f64> {
        state.store()?;
        let state = state.clone();
        let (profile, quota) = (profile.to_owned(), quota.to_owned());
        let day_start = Self::day_start(now_ms);
        let read = tokio::task::spawn_blocking(move || {
            state.store().map_or(Ok(None), |store| {
                QuotaSnapshots::day_baseline(store, &profile, &quota, day_start)
            })
        })
        .await;
        match read {
            Ok(Ok(row)) => row.and_then(|row| row.used_usd),
            Ok(Err(e)) => {
                tracing::warn!("cannot read the quota reading that starts the day: {e}");
                None
            }
            Err(e) => {
                tracing::warn!("quota baseline task failed: {e}");
                None
            }
        }
    }

    /// The budget of `quota` on the UTC day of `now_ms`. `None` when the quota has no dollar
    /// amounts or no reset date, or when the reset is already past.
    pub fn compute(
        quota: &ProfileUsageQuota,
        baseline_used_usd: Option<f64>,
        now_ms: u64,
    ) -> Option<DailyBudget> {
        let used_now = quota.used_usd?;
        let limit = quota.limit_usd?;
        let reset_ms = u64::try_from(parse_rfc3339_ms(quota.reset_date.as_deref()?)?).ok()?;
        let day_start = Self::day_start(now_ms);
        let days_left = reset_ms.saturating_sub(day_start).div_ceil(Self::DAY_MS);
        if days_left == 0 {
            return None;
        }
        // A reading above the current one means the quota reset since then.
        let today_used = baseline_used_usd.map(|before| {
            if used_now >= before {
                used_now - before
            } else {
                used_now
            }
        });
        let remaining_at_day_start = (limit - (used_now - today_used.unwrap_or(0.0))).max(0.0);
        let allowed =
            remaining_at_day_start / f64::from(u32::try_from(days_left).unwrap_or(u32::MAX));
        Some(DailyBudget {
            quota: quota.id.clone(),
            day: utc_iso8601(day_start)
                .get(..Self::UTC_DAY_CHARS)
                .unwrap_or_default()
                .to_owned(),
            today_used_usd: today_used.map(Self::cents),
            remaining_at_day_start_usd: Self::cents(remaining_at_day_start),
            days_left,
            allowed_per_day_usd: Self::cents(allowed),
            over_budget: today_used.is_some_and(|used| used > allowed),
        })
    }

    fn day_start(now_ms: u64) -> u64 {
        now_ms - now_ms % Self::DAY_MS
    }

    fn cents(usd: f64) -> f64 {
        (usd * Self::CENTS_PER_USD).round() / Self::CENTS_PER_USD
    }
}

#[cfg(test)]
#[allow(
    clippy::float_cmp,
    reason = "the budget rounds to cents, so fixtures compare exact decimals"
)]
mod tests {
    use std::collections::HashMap;
    use std::sync::Arc;

    use super::*;
    use crate::configs::HubConfig;
    use crate::schemas::quota_snapshot_row::QuotaSnapshotRow;
    use crate::services::fake_gh_cli::FakeGhCli;
    use crate::services::gh_cli::GhOutcome;
    use crate::services::memory_credential_store::MemoryCredentialStore;
    use crate::services::profile_usage::QuotaUnit;
    use crate::services::store::Store;

    /// 2026-12-08T00:00:00Z.
    const DEC_8_START_MS: u64 = 1_796_688_000_000;
    const HOUR_MS: u64 = 3_600_000;
    const RESET: &str = "2027-01-01T00:00:00.000Z";

    fn quota(used_usd: Option<f64>, reset: Option<&str>) -> ProfileUsageQuota {
        ProfileUsageQuota {
            id: "premium_interactions".into(),
            unit: QuotaUnit::Aic,
            used: used_usd.unwrap_or(0.0) * 100.0,
            entitlement: 153_800.0,
            remaining: None,
            remaining_percentage: 50.0,
            overage_permitted: None,
            reset_date: reset.map(str::to_owned),
            used_usd,
            limit_usd: used_usd.map(|_| 1538.0),
        }
    }

    fn reading(ts_ms: u64, used_usd: f64) -> QuotaSnapshotRow {
        QuotaSnapshotRow {
            ts_ms,
            profile: "copilot".into(),
            quota: "premium_interactions".into(),
            used: used_usd * 100.0,
            entitlement: 153_800.0,
            used_usd: Some(used_usd),
            limit_usd: Some(1538.0),
        }
    }

    fn state(store: Option<Store>) -> AppState {
        let vars: HashMap<String, String> = [
            ("LLM_HUB_PROFILES", "copilot"),
            ("LLM_HUB_COPILOT_BASE_URL", "http://127.0.0.1:9"),
        ]
        .iter()
        .map(|(key, value)| ((*key).to_string(), (*value).to_string()))
        .collect();
        AppState::with_seams(
            HubConfig::from_map(&vars).unwrap(),
            store,
            Arc::new(MemoryCredentialStore::default()),
            Arc::new(FakeGhCli::new(GhOutcome::NotInstalled)),
        )
        .unwrap()
    }

    #[test]
    fn the_day_start_remaining_spreads_over_the_days_left_counting_today() {
        let now = DEC_8_START_MS + 7 * HOUR_MS;
        let budget = DailyBudgets::compute(&quota(Some(480.0), Some(RESET)), Some(413.95), now)
            .expect("a dollar quota has a budget");

        assert_eq!(budget.day, "2026-12-08");
        assert_eq!(budget.days_left, 24);
        assert_eq!(budget.today_used_usd, Some(66.05));
        assert_eq!(budget.remaining_at_day_start_usd, 1124.05);
        assert_eq!(budget.allowed_per_day_usd, 46.84);
        assert!(budget.over_budget);
    }

    #[test]
    fn spend_under_the_share_is_not_over_budget() {
        let budget = DailyBudgets::compute(
            &quota(Some(420.0), Some(RESET)),
            Some(413.95),
            DEC_8_START_MS + HOUR_MS,
        )
        .unwrap();

        assert_eq!(budget.today_used_usd, Some(6.05));
        assert!(!budget.over_budget);
    }

    #[test]
    fn a_reset_since_the_baseline_counts_the_new_reading_in_full() {
        let budget = DailyBudgets::compute(
            &quota(Some(3.0), Some(RESET)),
            Some(1500.0),
            DEC_8_START_MS + HOUR_MS,
        )
        .unwrap();

        assert_eq!(budget.today_used_usd, Some(3.0));
        assert_eq!(budget.remaining_at_day_start_usd, 1538.0);
    }

    #[test]
    fn without_a_baseline_the_spend_is_unknown_and_never_over() {
        let budget =
            DailyBudgets::compute(&quota(Some(480.0), Some(RESET)), None, DEC_8_START_MS).unwrap();

        assert_eq!(budget.today_used_usd, None);
        assert_eq!(budget.remaining_at_day_start_usd, 1058.0);
        assert!(!budget.over_budget);
    }

    #[test]
    fn spend_over_the_limit_leaves_a_zero_share() {
        let budget = DailyBudgets::compute(
            &quota(Some(1600.0), Some(RESET)),
            Some(1590.0),
            DEC_8_START_MS,
        )
        .unwrap();

        assert_eq!(budget.allowed_per_day_usd, 0.0);
        assert!(budget.over_budget);
    }

    #[test]
    fn no_dollars_no_reset_or_a_past_reset_has_no_budget() {
        let now = DEC_8_START_MS;
        assert_eq!(
            DailyBudgets::compute(&quota(None, Some(RESET)), None, now),
            None
        );
        assert_eq!(
            DailyBudgets::compute(&quota(Some(1.0), None), None, now),
            None
        );
        assert_eq!(
            DailyBudgets::compute(&quota(Some(1.0), Some("not a date")), None, now),
            None
        );
        assert_eq!(
            DailyBudgets::compute(&quota(Some(1.0), Some("2026-12-01T00:00:00Z")), None, now),
            None
        );
    }

    #[tokio::test]
    async fn the_stored_reading_before_midnight_starts_the_day() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open("sqlite", Some(dir.path().join("q.db").to_str().unwrap())).unwrap();
        QuotaSnapshots::save(
            &store,
            &[
                reading(DEC_8_START_MS - 2 * HOUR_MS, 400.0),
                reading(DEC_8_START_MS - HOUR_MS / 4, 410.0),
                reading(DEC_8_START_MS + HOUR_MS, 430.0),
            ],
        )
        .unwrap();
        let state = state(Some(store));
        let usage = ProfileUsage::new(
            "test",
            DEC_8_START_MS,
            vec![quota(Some(450.0), Some(RESET))],
        );

        let budget =
            DailyBudgets::for_usage(&state, "copilot", &usage, DEC_8_START_MS + 2 * HOUR_MS)
                .await
                .unwrap();

        assert_eq!(budget.today_used_usd, Some(40.0));
    }

    #[tokio::test]
    async fn the_first_reading_of_the_day_starts_it_when_none_came_before() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open("sqlite", Some(dir.path().join("q.db").to_str().unwrap())).unwrap();
        QuotaSnapshots::save(
            &store,
            &[
                reading(DEC_8_START_MS + 3 * HOUR_MS, 430.0),
                reading(DEC_8_START_MS + HOUR_MS, 420.0),
            ],
        )
        .unwrap();
        let state = state(Some(store));
        let usage = ProfileUsage::new(
            "test",
            DEC_8_START_MS,
            vec![quota(Some(450.0), Some(RESET))],
        );

        let budget =
            DailyBudgets::for_usage(&state, "copilot", &usage, DEC_8_START_MS + 4 * HOUR_MS)
                .await
                .unwrap();

        assert_eq!(budget.today_used_usd, Some(30.0));
    }

    #[tokio::test]
    async fn without_a_store_or_a_dollar_quota_the_spend_is_unknown() {
        let usage = ProfileUsage::new(
            "test",
            DEC_8_START_MS,
            vec![quota(Some(450.0), Some(RESET))],
        );
        let budget = DailyBudgets::for_usage(&state(None), "copilot", &usage, DEC_8_START_MS)
            .await
            .unwrap();
        assert_eq!(budget.today_used_usd, None);

        let no_dollars = ProfileUsage::new("test", DEC_8_START_MS, vec![quota(None, Some(RESET))]);
        assert_eq!(
            DailyBudgets::for_usage(&state(None), "copilot", &no_dollars, DEC_8_START_MS).await,
            None
        );
    }

    #[tokio::test]
    async fn the_json_store_keeps_no_readings() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(
            "json",
            Some(dir.path().join("stats.json").to_str().unwrap()),
        )
        .unwrap();
        let usage = ProfileUsage::new(
            "test",
            DEC_8_START_MS,
            vec![quota(Some(450.0), Some(RESET))],
        );
        let budget =
            DailyBudgets::for_usage(&state(Some(store)), "copilot", &usage, DEC_8_START_MS)
                .await
                .unwrap();
        assert_eq!(budget.today_used_usd, None);
    }
}
