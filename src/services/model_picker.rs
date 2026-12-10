use std::cmp::Reverse;
use std::collections::HashMap;

use serde_json::Value;

use crate::dependencies::state::AppState;
use crate::routes::models::RECOMMENDED_MODEL;
use crate::schemas::insights::solver_verdict::SolverVerdict;
use crate::schemas::model_context::strip_window_suffix;
use crate::services::copilot_auto::AutoTier;
use crate::services::store::now_ms;

const USAGE_WINDOW_MS: u64 = 30 * 86_400_000;
const LONG_CONTEXT_SUFFIX: &str = "[1m]";

/// Refreshes the usage counts and the verified solver outcomes the router reads.
pub(crate) async fn refresh_usage(state: &AppState) {
    refresh_request_counts(state).await;
    refresh_verdicts(state).await;
    refresh_task_model_scores(state).await;
}

async fn refresh_task_model_scores(state: &AppState) {
    let worker_state = state.clone();
    let result = tokio::task::spawn_blocking(move || {
        let store = worker_state.store()?;
        match store.task_model_scores(now_ms().saturating_sub(30 * 86_400_000)) {
            Ok(scores) => Some(Ok(scores)),
            Err(error) => Some(Err(error)),
        }
    })
    .await;
    match result {
        Ok(Some(Ok(scores))) => state.set_task_model_scores(scores),
        Ok(Some(Err(error))) => tracing::warn!("task outcome score refresh failed: {error}"),
        Ok(None) => state.set_task_model_scores(HashMap::new()),
        Err(error) => tracing::warn!("task outcome score refresh failed: {error}"),
    }
}

/// Loads verified solver outcomes of the usage window. Orchestrators that judge a node post
/// their verdict to the attempt outcome API, so their verdicts arrive here too.
async fn refresh_verdicts(state: &AppState) {
    let worker_state = state.clone();
    let result = tokio::task::spawn_blocking(move || {
        let store = worker_state.store()?;
        match store.usage_verdicts(Some(now_ms().saturating_sub(USAGE_WINDOW_MS))) {
            Ok(verdicts) => Some(tally_verdicts(&verdicts)),
            Err(error) => {
                tracing::warn!(%error, "solver verdict refresh failed, keeping the last tally");
                None
            }
        }
    })
    .await;
    match result {
        Ok(Some(tally)) => state.set_model_verdicts(tally),
        Ok(None) => {}
        Err(error) => tracing::warn!(%error, "solver verdict worker failed"),
    }
}

/// `(passes, fails)` per model id without `[1m]`.
fn tally_verdicts(verdicts: &[SolverVerdict]) -> HashMap<String, (u32, u32)> {
    let mut tally: HashMap<String, (u32, u32)> = HashMap::new();
    for verdict in verdicts {
        let entry = tally
            .entry(strip_window_suffix(&verdict.model).0.to_owned())
            .or_default();
        if verdict.passed {
            entry.0 = entry.0.saturating_add(1);
        } else {
            entry.1 = entry.1.saturating_add(1);
        }
    }
    tally
}

async fn refresh_request_counts(state: &AppState) {
    let worker_state = state.clone();
    let result = tokio::task::spawn_blocking(move || {
        let Some(store) = worker_state.store() else {
            return worker_state.stats().model_request_counts();
        };
        match store.model_request_counts(now_ms().saturating_sub(USAGE_WINDOW_MS)) {
            Ok(counts) => counts,
            Err(error) => {
                tracing::warn!(%error, "model usage refresh failed, using live request counts");
                worker_state.stats().model_request_counts()
            }
        }
    })
    .await;
    match result {
        Ok(counts) => state.set_model_usage(counts),
        Err(error) => tracing::warn!(%error, "model usage worker failed"),
    }
}

pub(crate) fn sort_models(payload: &mut Value, state: &AppState) {
    let Some(models) = payload.get_mut("data").and_then(Value::as_array_mut) else {
        return;
    };
    sort_by_usage(models, &state.model_usage());
}

fn sort_by_usage(models: &mut [Value], usage: &HashMap<String, u64>) {
    models.sort_by_cached_key(|model| {
        let id = model.get("id").and_then(Value::as_str).unwrap_or_default();
        let lookup = id.strip_suffix(LONG_CONTEXT_SUFFIX).unwrap_or(id);
        let tier = lookup
            .split_once('/')
            .and_then(|(_, bare)| AutoTier::from_model(bare));
        let requests = if tier.is_some() {
            0
        } else {
            usage.get(lookup).copied().unwrap_or(0)
        };
        let tier_order = tier.and_then(|tier| {
            AutoTier::ALL
                .iter()
                .position(|candidate| *candidate == tier)
        });
        let profile = if tier.is_some() {
            id.split_once('/').map_or("", |(profile, _)| profile)
        } else {
            ""
        };
        (
            id != RECOMMENDED_MODEL,
            tier.is_none(),
            Reverse(requests),
            profile.to_string(),
            tier_order,
            id.to_string(),
        )
    });
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;
    use crate::schemas::attempt_outcome::OutcomeCode;

    #[test]
    fn auto_choices_precede_usage_ranked_models_with_deterministic_ties() {
        let mut models = vec![
            json!({"id": "copilot/zero-z"}),
            json!({"id": "copilot/auto-turbo"}),
            json!({"id": "copilot/fusion"}),
            json!({"id": "copilot/opus[1m]"}),
            json!({"id": "local/qwen"}),
            json!({"id": "copilot/auto-intelligence"}),
            json!({"id": "copilot/auto"}),
            json!({"id": "copilot/auto-efficiency"}),
            json!({"id": "other/auto"}),
        ];
        let usage = HashMap::from([
            ("copilot/opus".to_string(), 40),
            ("local/qwen".to_string(), 7),
            ("copilot/auto-turbo".to_string(), 100),
        ]);
        sort_by_usage(&mut models, &usage);
        let ids: Vec<&str> = models
            .iter()
            .map(|model| model["id"].as_str().unwrap())
            .collect();
        assert_eq!(
            ids,
            [
                "copilot/auto-efficiency",
                "copilot/auto",
                "copilot/auto-intelligence",
                "other/auto",
                "copilot/auto-turbo",
                "copilot/opus[1m]",
                "local/qwen",
                "copilot/fusion",
                "copilot/zero-z",
            ]
        );
        let ordered = models.clone();
        models.reverse();
        sort_by_usage(&mut models, &usage);
        assert_eq!(models, ordered);
    }

    #[tokio::test]
    async fn persistent_counts_are_cached_and_refresh_failures_use_live_counts() {
        use crate::configs::HubConfig;
        use crate::services::fake_gh_cli::FakeGhCli;
        use crate::services::gh_cli::GhOutcome;
        use crate::services::memory_credential_store::MemoryCredentialStore;
        use crate::services::stats::RequestOutcome;
        use crate::services::store::Store;
        use std::sync::Arc;

        let config = HubConfig::from_map(&HashMap::from([
            ("LLM_HUB_PROFILES".into(), "p".into()),
            ("LLM_HUB_P_BASE_URL".into(), "http://127.0.0.1:9".into()),
        ]))
        .unwrap();
        let store = Store::open("sqlite", Some(":memory:")).unwrap();
        let state = AppState::with_seams(
            config,
            Some(store),
            Arc::new(MemoryCredentialStore::default()),
            Arc::new(FakeGhCli::new(GhOutcome::NotInstalled)),
        )
        .unwrap();
        let mut outcome = RequestOutcome {
            profile: "p".into(),
            model_key: "p/z".into(),
            status: 200,
            ts_ms: now_ms(),
            latency_ms: 1,
            ttft_ms: None,
            tokens_in: 0,
            tokens_out: 0,
            cache_read_tokens: 0,
            cache_write_tokens: 0,
            uncached_input_tokens: None,
            error: None,
            client: None,
            session_id: None,
            worker: None,
            routed_by: None,
            attempt: None,
            role: None,
            data_policy: None,
            served_provider: None,
            traceparent: None,
            task_id: None,
            source: None,
        };
        state.store().unwrap().record(&outcome).unwrap();
        save_verdict(&state, "a1", "p/z[1m]", OutcomeCode::TestsPassed);
        save_verdict(&state, "a2", "p/z", OutcomeCode::ReviewRejected);
        refresh_usage(&state).await;
        assert_eq!(state.model_usage().get("p/z"), Some(&1));
        assert_eq!(state.model_verdicts().get("p/z"), Some(&(1, 1)));
        let poisoned = state.clone();
        assert!(
            std::thread::spawn(move || {
                let Store::Sqlite(conn) = poisoned.store().unwrap() else {
                    panic!("expected sqlite");
                };
                let _guard = conn.lock().unwrap();
                panic!("poison store for warm-read regression");
            })
            .join()
            .is_err()
        );
        let mut payload = json!({"data": [{"id": "p/a"}, {"id": "p/z[1m]"}]});
        sort_models(&mut payload, &state);
        assert_eq!(payload["data"][0]["id"], "p/z[1m]");
        outcome.model_key = "p/a".into();
        state.stats().record(&outcome);
        refresh_usage(&state).await;
        assert_eq!(state.model_usage().get("p/a"), Some(&1));
        assert!(!state.model_usage().contains_key("p/z"));
        assert_eq!(state.model_verdicts().get("p/z"), Some(&(1, 1)));
    }

    fn save_verdict(state: &AppState, attempt: &str, model: &str, code: OutcomeCode) {
        use crate::schemas::attempt_outcome::{AttemptOutcome, OutcomeSource};
        use crate::schemas::selection_event::SelectionEvent;
        use crate::schemas::selection_stage::SelectionStage;
        use crate::schemas::selection_state::SelectionState;

        let store = state.store().unwrap();
        let now = now_ms();
        let event = SelectionEvent {
            seq: now + u64::from(attempt.as_bytes()[1]),
            ts_ms: now,
            attempt: Some(attempt.into()),
            ..SelectionEvent::new(SelectionStage::Solver, SelectionState::Completed, model)
        };
        store.save_selection_events(&[event], now, -1).unwrap();
        let outcome = AttemptOutcome {
            code,
            source: OutcomeSource::Review,
        };
        store
            .save_attempt_outcome(attempt, None, &outcome, now)
            .unwrap();
    }

    #[test]
    fn verdicts_tally_per_model_without_the_window_suffix() {
        let verdict = |model: &str, passed| SolverVerdict {
            model: model.to_owned(),
            worker: None,
            passed,
            ts_ms: 0,
        };
        let tally = tally_verdicts(&[
            verdict("p/m", true),
            verdict("p/m[1m]", false),
            verdict("p/m", true),
            verdict("p/n", false),
        ]);
        assert_eq!(tally.get("p/m"), Some(&(2, 1)));
        assert_eq!(tally.get("p/n"), Some(&(0, 1)));
        assert!(tally_verdicts(&[]).is_empty());
    }

    #[test]
    fn accepted_aliases_belong_to_auto_group() {
        let mut models = vec![
            json!({"id": "p/ordinary"}),
            json!({"id": "p/auto-max"}),
            json!({"id": "p/auto-balanced"}),
            json!({"id": "p/auto-eco"}),
        ];
        sort_by_usage(&mut models, &HashMap::from([("p/ordinary".into(), 99)]));
        assert_eq!(models[0]["id"], "p/auto-eco");
        assert_eq!(models[1]["id"], "p/auto-balanced");
        assert_eq!(models[2]["id"], "p/auto-max");
        assert_eq!(models[3]["id"], "p/ordinary");
    }

    #[test]
    fn recommended_smart_auto_balance_sorts_first() {
        let mut models = vec![
            json!({"id": "hub/smart-auto-intelligence"}),
            json!({"id": "copilot/auto"}),
            json!({"id": "hub/smart-auto-balance"}),
        ];

        sort_by_usage(&mut models, &HashMap::new());

        let ids: Vec<&str> = models
            .iter()
            .map(|model| model["id"].as_str().unwrap())
            .collect();
        assert_eq!(
            ids,
            [
                "hub/smart-auto-balance",
                "copilot/auto",
                "hub/smart-auto-intelligence",
            ]
        );
    }
}
