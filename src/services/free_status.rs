use serde_json::{Value, json};

use crate::dependencies::state::AppState;
use crate::services::data_policy::DataPolicy;
use crate::services::provider_presets::{self, ProviderPreset};

/// Free-provider status for the `free/*` groups: key present, cooldown, quota and models.
#[derive(Debug)]
pub struct FreeStatus;

impl FreeStatus {
    /// One row per free preset, plus whether each group has a provider that can serve now.
    #[must_use]
    pub fn report(state: &AppState) -> Value {
        let health = crate::services::provider_health::health(state);
        let empty = Vec::new();
        let health_rows = health["providers"].as_array().unwrap_or(&empty);
        let catalog = state.model_cache();
        let ids = catalog
            .as_ref()
            .and_then(|cached| cached.payload["data"].as_array())
            .map_or(&empty, |data| data);
        let providers: Vec<Value> = provider_presets::all()
            .iter()
            .map(|preset| Self::row(state, preset, health_rows, ids))
            .collect();
        let ready = |policy: Option<DataPolicy>| {
            providers.iter().any(|row| {
                row["state"] == "ready"
                    && policy.is_none_or(|wanted| row["data_policy"] == wanted.as_str())
            })
        };
        json!({
            "providers": providers,
            "groups": {
                "free/auto": { "ready": ready(None) },
                "free/private": { "ready": ready(Some(DataPolicy::NoTrain)) },
            },
        })
    }

    fn row(state: &AppState, preset: &ProviderPreset, health: &[Value], ids: &[Value]) -> Value {
        let config = state.config();
        let profile = config
            .profiles
            .iter()
            .find(|profile| profile.provider.as_deref() == Some(preset.name));
        let mut row = json!({
            "provider": preset.name,
            "display_name": preset.display_name,
            "data_policy": preset.policy.as_str(),
            "known_requests_per_day": preset.requests_per_day,
            "configured": profile.is_some(),
            "enabled": profile.is_some_and(|p| p.enabled),
            "has_key": profile.is_some_and(|p| !p.api_key.trim().is_empty()),
            "profile": profile.map(|p| p.name.clone()),
            "models": [],
        });
        let Some(profile) = profile else {
            row["state"] = json!("no_key");
            return row;
        };
        let live = health.iter().find(|item| item["profile"] == profile.name);
        let get = |key: &str| live.map_or(Value::Null, |item| item[key].clone());
        row["healthy"] = get("healthy");
        row["remaining_requests"] = get("remaining_requests");
        row["reset_at"] = get("reset_at");
        row["cooled_until_ms"] = get("cooled_until_ms");
        row["cooldown_reason"] = get("cooldown_reason");
        let prefix = format!("{}/", profile.name);
        row["models"] = ids
            .iter()
            .filter_map(|item| item["id"].as_str())
            .filter(|id| id.starts_with(&prefix))
            .map(|id| json!(id))
            .collect();
        row["state"] = json!(Self::state(&row, live));
        row
    }

    fn state(row: &Value, live: Option<&Value>) -> &'static str {
        if row["has_key"] != true || row["enabled"] != true {
            return "no_key";
        }
        let cooling = live.is_some_and(|item| item["cooled_for_ms"].as_u64().unwrap_or(0) > 0);
        if cooling {
            return "cooling";
        }
        if row["remaining_requests"]
            .as_f64()
            .is_some_and(|left| left <= 0.0)
        {
            return "exhausted";
        }
        if row["healthy"] == false {
            return "unhealthy";
        }
        "ready"
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;

    use super::*;

    fn state(vars: &[(&str, &str)]) -> AppState {
        let vars: HashMap<String, String> = vars
            .iter()
            .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
            .collect();
        let config = crate::configs::HubConfig::from_map(&vars).unwrap();
        let dir = tempfile::tempdir().unwrap();
        let store =
            crate::services::store::Store::open("json", dir.path().join("stats.json").to_str())
                .unwrap();
        AppState::new_in(
            config,
            Some(store),
            crate::HubRuntime::in_dir(dir.path(), vars),
        )
        .unwrap()
    }

    fn find<'a>(report: &'a Value, name: &str) -> &'a Value {
        report["providers"]
            .as_array()
            .unwrap()
            .iter()
            .find(|row| row["provider"] == name)
            .unwrap()
    }

    #[test]
    fn a_fresh_hub_lists_every_preset_without_a_key_and_no_group_ready() {
        let report = FreeStatus::report(&state(&[]));

        let rows = report["providers"].as_array().unwrap();
        assert_eq!(rows.len(), provider_presets::all().len());
        assert!(rows.iter().all(|row| row["state"] == "no_key"));
        assert!(rows.iter().all(|row| row["has_key"] == false));
        assert_eq!(report["groups"]["free/auto"]["ready"], false);
        assert_eq!(report["groups"]["free/private"]["ready"], false);
    }

    #[test]
    fn a_keyed_no_train_provider_makes_both_groups_ready() {
        let report = FreeStatus::report(&state(&[
            ("LLM_HUB_PROFILES", "groq"),
            ("LLM_HUB_GROQ_BASE_URL", "https://groq.test/v1"),
            ("LLM_HUB_GROQ_API_KEY", "k"),
            ("LLM_HUB_GROQ_PROVIDER", "groq"),
            ("LLM_HUB_GROQ_DATA_POLICY", "no-train"),
        ]));

        let groq = find(&report, "groq");
        assert_eq!(groq["state"], "ready");
        assert_eq!(groq["has_key"], true);
        assert_eq!(groq["profile"], "groq");
        assert_eq!(report["groups"]["free/private"]["ready"], true);
        assert_eq!(find(&report, "cerebras")["state"], "no_key");
    }

    #[test]
    fn a_may_train_key_alone_keeps_the_private_group_waiting() {
        let report = FreeStatus::report(&state(&[
            ("LLM_HUB_PROFILES", "gemini"),
            ("LLM_HUB_GEMINI_BASE_URL", "https://gemini.test/v1"),
            ("LLM_HUB_GEMINI_API_KEY", "k"),
            ("LLM_HUB_GEMINI_PROVIDER", "gemini"),
            ("LLM_HUB_GEMINI_DATA_POLICY", "may-train"),
        ]));

        assert_eq!(report["groups"]["free/auto"]["ready"], true);
        assert_eq!(report["groups"]["free/private"]["ready"], false);
    }

    #[test]
    fn a_disabled_or_keyless_profile_is_no_key() {
        let report = FreeStatus::report(&state(&[
            ("LLM_HUB_PROFILES", "groq"),
            ("LLM_HUB_GROQ_BASE_URL", "https://groq.test/v1"),
            ("LLM_HUB_GROQ_PROVIDER", "groq"),
        ]));

        let groq = find(&report, "groq");
        assert_eq!(groq["configured"], true);
        assert_eq!(groq["has_key"], false);
        assert_eq!(groq["state"], "no_key");
    }

    #[test]
    fn state_reports_exhausted_unhealthy_and_cooling() {
        let base = json!({"has_key": true, "enabled": true, "healthy": true});
        assert_eq!(FreeStatus::state(&base, None), "ready");
        let exhausted = json!({"has_key": true, "enabled": true, "remaining_requests": 0.0});
        assert_eq!(FreeStatus::state(&exhausted, None), "exhausted");
        let unhealthy = json!({"has_key": true, "enabled": true, "healthy": false});
        assert_eq!(FreeStatus::state(&unhealthy, None), "unhealthy");
        let cooling = json!({"cooled_for_ms": 5000});
        assert_eq!(FreeStatus::state(&base, Some(&cooling)), "cooling");
    }
}
