use std::time::Instant;

use serde_json::{Value, json};

use crate::dependencies::state::AppState;
use crate::services::profile_usage::QuotaUnit;

#[must_use]
pub fn health(state: &AppState) -> Value {
    let now = Instant::now();
    let model_health = state.model_health();
    let model_rows = model_health.report(now);
    let cooldowns = model_health.profile_report(now);
    let rows = state
        .config()
        .profiles
        .iter()
        .filter(|profile| profile.provider.is_some())
        .map(|profile| {
            let health_rows = model_rows
                .iter()
                .filter(|row| row.model.starts_with(&format!("{}/", profile.name)))
                .collect::<Vec<_>>();
            let cooled = cooldowns.iter().find(|row| row.profile == profile.name);
            let usage = state.profile_usage().cached(&profile.name);
            let mut remaining_requests = None;
            let mut remaining_tokens = None;
            let mut reset_at = None;
            if let Some(usage) = usage {
                for quota in &usage.quotas {
                    let remaining = quota
                        .remaining
                        .unwrap_or_else(|| (quota.entitlement - quota.used).max(0.0));
                    match quota.unit {
                        QuotaUnit::Requests => remaining_requests = Some(remaining),
                        QuotaUnit::Tokens | QuotaUnit::Aic => remaining_tokens = Some(remaining),
                        QuotaUnit::Usd => {}
                    }
                    if reset_at.is_none() {
                        reset_at.clone_from(&quota.reset_date);
                    }
                }
            }
            if remaining_requests.is_none() {
                remaining_requests = profile.known_quota_requests_per_day.map(|known| {
                    #[allow(
                        clippy::cast_precision_loss,
                        reason = "quota values are serialized as JSON display numbers and exact integer precision is not required"
                    )]
                    {
                        known as f64
                    }
                });
            }
            json!({
                "name": profile.provider.as_deref().unwrap_or(&profile.name),
                "profile": profile.name,
                "display_name": profile.label(),
                "enabled": profile.enabled,
                "healthy": state.upstream_health().get(&profile.name).copied(),
                "data_policy": profile.data_policy.as_str(),
                "remaining_requests": remaining_requests,
                "remaining_tokens": remaining_tokens,
                "reset_at": reset_at,
                "cooled_for_ms": cooled.map_or(0, |row| row.cooled_for_ms),
                "cooled_until_ms": cooled.map(|row| row.cooled_until_ms),
                "cooldown_reason": cooled.map(|row| row.reason.as_str()),
                "models": health_rows.iter().map(|row| json!({
                    "model": row.model,
                    "error_rate": row.error_rate,
                    "cooled_for_ms": row.cooled_for_ms,
                    "cooled_until_ms": row.cooled_until_ms,
                    "ttft_ms": row.ttft_ms,
                })).collect::<Vec<_>>(),
            })
        })
        .collect::<Vec<_>>();
    json!({ "providers": rows })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn health_reports_provider_policy_and_known_quota() {
        let vars = std::collections::HashMap::from([
            ("LLM_HUB_PROFILES".into(), "private".into()),
            (
                "LLM_HUB_PRIVATE_BASE_URL".into(),
                "https://private.test/v1".into(),
            ),
            ("LLM_HUB_PRIVATE_PROVIDER".into(), "zen".into()),
            ("LLM_HUB_PRIVATE_DATA_POLICY".into(), "no-train".into()),
            (
                "LLM_HUB_PRIVATE_KNOWN_QUOTA_REQUESTS_PER_DAY".into(),
                "14400".into(),
            ),
        ]);
        let config = crate::configs::HubConfig::from_map(&vars).unwrap();
        let dir = tempfile::tempdir().unwrap();
        let store =
            crate::services::store::Store::open("json", dir.path().join("stats.json").to_str())
                .unwrap();
        let state = AppState::new_in(
            config,
            Some(store),
            crate::HubRuntime::in_dir(dir.path(), vars),
        )
        .unwrap();

        let row = &health(&state)["providers"][0];

        assert_eq!(row["name"], "zen");
        assert_eq!(row["data_policy"], "no-train");
        assert_eq!(row["remaining_requests"], 14_400.0);
    }

    #[test]
    fn health_omits_legacy_profiles_without_provider_identity() {
        let vars = std::collections::HashMap::new();
        let config = crate::configs::HubConfig::from_map(&vars).unwrap();
        let dir = tempfile::tempdir().unwrap();
        let store =
            crate::services::store::Store::open("json", dir.path().join("stats.json").to_str())
                .unwrap();
        let runtime = crate::HubRuntime::in_dir(dir.path(), std::collections::HashMap::new());
        let state = AppState::new_in(config, Some(store), runtime).unwrap();

        assert_eq!(health(&state)["providers"], json!([]));
    }
}
