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
            "order": state.free_order().current(),
            "token_limits": state.output_caps().report(),
            "quota": state.quota().report(crate::services::store::now_ms()),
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
            // Chat refuses an excluded model with 404, so the status must not offer it.
            .filter(|id| !profile.excludes_model(&id[prefix.len()..]))
            .map(|id| json!(id))
            .collect();
        row["keys"] = Self::keys(state, profile, &row);
        row["state"] = json!(Self::state(&row, live));
        Self::add_probes(state, profile, &mut row);
        row
    }

    /// Adds what the probes learned. A key that is fine but has no model it can call is
    /// `no_working_model`, with the reason, so the card never says ready for it.
    fn add_probes(state: &AppState, profile: &crate::configs::ProfileConfig, row: &mut Value) {
        let Some(report) = crate::services::model_prober::report(state, profile)
            .as_object()
            .cloned()
        else {
            return;
        };
        for (key, value) in report {
            row[key] = value;
        }
        if row["state"] == "ready" && row["verification"] == "no_working_model" {
            row["state"] = json!("no_working_model");
        }
    }

    /// One entry per key: its position, last 4 characters and state. Never the key. A profile with a
    /// single key is not tracked by the key pool, so it follows the cooldown of the whole profile.
    fn keys(state: &AppState, profile: &crate::configs::ProfileConfig, row: &Value) -> Value {
        let keys = profile.keys();
        let mut rows = serde_json::to_value(state.key_pool().snapshot(
            &profile.name,
            &keys,
            std::time::Instant::now(),
        ))
        .unwrap_or_default();
        if let (1, Some(first)) = (keys.len(), rows.get_mut(0)) {
            let left = row["cooled_until_ms"]
                .as_u64()
                .map(|until| until.saturating_sub(crate::services::store::now_ms()));
            if let Some(ms) = left.filter(|ms| *ms > 0) {
                first["state"] = json!("cooling");
                first["cooling_seconds"] = json!(ms.div_ceil(1000));
            }
        }
        rows
    }

    fn state(row: &Value, live: Option<&Value>) -> &'static str {
        if row["has_key"] != true || row["enabled"] != true {
            return "no_key";
        }
        if let Some(keys) = row["keys"].as_array().filter(|keys| keys.len() > 1)
            && !keys.iter().any(|key| key["state"] == "ready")
        {
            let cooling = keys.iter().any(|key| key["state"] == "cooling");
            return if cooling { "cooling" } else { "unhealthy" };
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

    fn groq_keys(extra: &[(&str, &str)]) -> AppState {
        let mut vars = vec![
            ("LLM_HUB_PROFILES", "groq"),
            ("LLM_HUB_GROQ_BASE_URL", "https://groq.test/v1"),
            ("LLM_HUB_GROQ_API_KEY", "gsk-aaaa1111"),
            ("LLM_HUB_GROQ_PROVIDER", "groq"),
            ("LLM_HUB_GROQ_DATA_POLICY", "no-train"),
        ];
        vars.extend_from_slice(extra);
        state(&vars)
    }

    #[test]
    fn an_excluded_model_is_not_listed_because_chat_refuses_it() {
        let state = groq_keys(&[("LLM_HUB_GROQ_EXCLUDE_MODELS", "minimax/*")]);
        state.set_model_cache(json!({"data": [
            {"id": "groq/llama-3.3-70b"},
            {"id": "groq/minimax/minimax-m2.5"},
        ]}));
        let report = FreeStatus::report(&state);
        assert_eq!(
            find(&report, "groq")["models"],
            json!(["groq/llama-3.3-70b"])
        );
    }

    #[test]
    fn a_keyed_provider_with_no_model_the_key_can_call_is_not_ready() {
        use crate::services::model_probe::{ProbeEntry, ProbeState};
        let state = groq_keys(&[]);
        state.set_model_descriptors(vec![
            crate::schemas::model_descriptor::ModelDescriptor::for_test("groq/llama-3.3-70b"),
        ]);
        let before = FreeStatus::report(&state);
        assert_eq!(find(&before, "groq")["state"], "ready");
        assert_eq!(find(&before, "groq")["verification"], "unprobed");
        assert_eq!(
            find(&before, "groq")["models_verified"][0]["state"],
            "unprobed"
        );

        state.model_probes().record(
            "groq/llama-3.3-70b",
            ProbeEntry::after(None, ProbeState::Balance, 5, None, "no package", 1),
        );
        let after = FreeStatus::report(&state);

        let groq = find(&after, "groq");
        assert_eq!(groq["state"], "no_working_model");
        assert_eq!(groq["verified_count"], 0);
        assert_eq!(groq["candidate_count"], 1);
        assert_eq!(groq["reason"]["state"], "balance");
        assert_eq!(groq["models_verified"][0]["detail"], "no package");
        assert_eq!(after["groups"]["free/auto"]["ready"], false);
        assert_eq!(after["groups"]["free/private"]["ready"], false);
    }

    #[test]
    fn a_verified_model_makes_the_provider_ready_and_lists_its_latency() {
        use crate::services::model_probe::{ProbeEntry, ProbeState};
        let state = groq_keys(&[]);
        state.set_model_descriptors(vec![
            crate::schemas::model_descriptor::ModelDescriptor::for_test("groq/llama-3.3-70b"),
        ]);
        state.model_probes().record(
            "groq/llama-3.3-70b",
            ProbeEntry::after(
                None,
                ProbeState::Works,
                420,
                Some(true),
                "",
                crate::services::store::now_ms(),
            ),
        );

        let report = FreeStatus::report(&state);

        let groq = find(&report, "groq");
        assert_eq!(groq["state"], "ready");
        assert_eq!(groq["verified_count"], 1);
        assert_eq!(groq["models_verified"][0]["latency_ms"], 420);
        assert_eq!(groq["models_verified"][0]["tools"], true);
        assert_eq!(groq["verification"], "verified");
    }

    #[test]
    fn keys_are_listed_by_last4_and_state_never_the_key() {
        let state = groq_keys(&[("LLM_HUB_GROQ_API_KEY_2", "gsk-bbbb2222")]);
        let pool = state.key_pool();
        let now = std::time::Instant::now();
        pool.pick("groq", 2, now);
        pool.report("groq", 0, 429, now);

        let report = FreeStatus::report(&state);

        let groq = find(&report, "groq");
        assert_eq!(groq["keys"][0]["last4"], "1111");
        assert_eq!(groq["keys"][0]["state"], "cooling");
        assert!(groq["keys"][0]["cooling_seconds"].as_u64().unwrap() > 0);
        assert_eq!(groq["keys"][1]["last4"], "2222");
        assert_eq!(groq["keys"][1]["state"], "ready");
        assert_eq!(groq["state"], "ready");
        assert!(!report.to_string().contains("gsk-"));
    }

    #[test]
    fn the_provider_cools_when_every_key_cools_and_fails_when_every_key_is_invalid() {
        let state = groq_keys(&[("LLM_HUB_GROQ_API_KEY_2", "gsk-bbbb2222")]);
        let now = std::time::Instant::now();
        state.key_pool().pick("groq", 2, now);
        state.key_pool().report("groq", 0, 429, now);
        state.key_pool().report("groq", 1, 429, now);
        assert_eq!(
            find(&FreeStatus::report(&state), "groq")["state"],
            "cooling"
        );

        state.key_pool().report("groq", 0, 401, now);
        state.key_pool().report("groq", 1, 403, now);
        assert_eq!(
            find(&FreeStatus::report(&state), "groq")["state"],
            "unhealthy"
        );
    }

    #[test]
    fn one_key_lists_one_ready_entry() {
        let report = FreeStatus::report(&groq_keys(&[]));

        let keys = find(&report, "groq")["keys"].as_array().unwrap().clone();
        assert_eq!(keys.len(), 1);
        assert_eq!(keys[0]["state"], "ready");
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
