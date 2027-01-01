use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use sha2::{Digest, Sha256};
use tokio::sync::Notify;

use crate::configs::HubConfig;
use crate::dependencies::state::AppState;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReloadKind {
    Hot,
    /// Bind/port or store settings changed — process must restart to apply.
    NeedsRestart,
}

/// Re-read `.env`, swap config/clients, drop the models cache.
/// Returns whether a process restart is required for listen/store changes.
pub fn reload(state: &AppState) -> Result<ReloadKind, String> {
    let previous = state.config();
    let vars = state.runtime().load_vars();
    let next = HubConfig::from_map(&vars)?;
    if requires_restart(&previous, &next) {
        return Ok(ReloadKind::NeedsRestart);
    }
    state.swap_config(next)?;
    state.clear_model_cache();
    // Re-applies `exclude_models` to the descriptors Smart Auto reads before the next refresh.
    state.set_model_descriptors(state.all_model_descriptors().iter().cloned().collect());
    Ok(ReloadKind::Hot)
}

fn requires_restart(previous: &HubConfig, next: &HubConfig) -> bool {
    previous.bind != next.bind
        || previous.port != next.port
        || previous.persistent != next.persistent
        || previous.store_kind != next.store_kind
        || previous.store_path != next.store_path
}

/// Poll `.env` content hash; hot-reload on change, or exit so a supervisor
/// restarts us when listen/store settings change.
pub fn spawn_env_watcher(state: AppState, restart_notify: Arc<Notify>) {
    let Some(env_file) = state.runtime().env_file().map(Path::to_path_buf) else {
        return;
    };
    tokio::spawn(async move {
        let mut last_hash = env_file_hash(&env_file);
        let mut interval = tokio::time::interval(state.config().timings.env_watch_interval);
        interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            interval.tick().await;
            let hash = env_file_hash(&env_file);
            if hash == last_hash {
                continue;
            }
            // Editors often write via temp+rename; give the final file a moment
            // to settle before parsing.
            tokio::time::sleep(Duration::from_millis(150)).await;
            let settled = env_file_hash(&env_file);
            if settled != hash {
                continue;
            }
            last_hash = settled;
            match reload(&state) {
                Ok(ReloadKind::Hot) => {
                    tracing::info!("reloaded config from {}", env_file.display());
                }
                Ok(ReloadKind::NeedsRestart) => {
                    tracing::info!(
                        "{} changed bind/port/store settings — restarting to apply",
                        env_file.display()
                    );
                    restart_notify.notify_one();
                    return;
                }
                Err(e) => {
                    tracing::warn!("ignored invalid {} change: {e}", env_file.display());
                }
            }
        }
    });
}

fn env_file_hash(path: &Path) -> Option<[u8; 32]> {
    let bytes = std::fs::read(path).ok()?;
    let digest = Sha256::digest(bytes);
    let mut out = [0u8; 32];
    out.copy_from_slice(&digest);
    Some(out)
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;

    use super::*;
    use crate::configs::{KeepWarmConfig, ProfileConfig, TokenRates};

    #[allow(
        clippy::zero_sized_map_values,
        reason = "UsageSource is an enum meant to gain variants"
    )]
    fn sample(bind: &str, port: u16) -> HubConfig {
        HubConfig {
            bind: bind.into(),
            port,
            usage_sources: HashMap::new(),
            profiles: vec![ProfileConfig {
                name: "local".into(),
                display_name: None,
                base_url: "http://127.0.0.1:1/v1".into(),
                api_key: String::new(),
                extra_headers: vec![],
                timeout_ms: None,
                enabled: true,
                static_models: vec![],
                pricing: TokenRates::default(),
                model_prices: HashMap::default(),
                managed: None,
                copilot: None,
                peer: None,
                keep_warm: true,
                exclude_models: Vec::new(),
                first_byte_timeout_ms: None,
                tuner: crate::configs::LocalTunerConfig::default(),
                local: None,
                budget_monthly_usd: None,
                quota_cooldown: Some(Duration::from_secs(
                    crate::consts::DEFAULT_QUOTA_COOLDOWN_SECS,
                )),
                bedrock_chat_cache: None,
                data_policy: crate::services::data_policy::DataPolicy::default(),
                provider: None,
                known_quota_requests_per_day: None,
                extra_api_keys: Vec::new(),
            }],
            master_key: None,
            smart_auto_presets: std::collections::BTreeMap::new(),
            smart_auto_rules_env: None,
            opencode_context_caps: crate::configs::OpencodeContextCaps::default(),
            extensions_disabled: vec![],
            default_fallbacks: vec![],
            max_replay_bytes: 1,
            max_request_body_bytes: crate::consts::DEFAULT_MAX_REQUEST_BODY_BYTES,
            config_readonly: false,
            persistent: false,
            store_kind: "sqlite".into(),
            store_path: None,
            auto_update: false,
            update_schedule: crate::services::update_schedule::DEFAULT_SCHEDULE.into(),
            update_level: crate::services::update_level::UpdateLevel::default(),
            cutoffs: None,
            copilot_business_only: false,
            stream_role_inject: true,
            copilot_guard_models: vec![],
            copilot_strip_sampling_models: vec![],
            sse_keepalive: None,
            first_byte_timeout: None,
            quota_cooldown: Some(Duration::from_secs(
                crate::consts::DEFAULT_QUOTA_COOLDOWN_SECS,
            )),
            deadline: None,
            copilot_prices_refresh: None,
            keep_warm: KeepWarmConfig::default(),
            media_fallback: crate::configs::MediaFallbackConfig::default(),
            pricing: TokenRates::default(),
            cache_warning_prompt: false,
            local_tuner_enabled: false,
            notify: crate::configs::NotifyConfig::default(),
            budget_monthly_usd: None,
            smart_auto_explore_bp: 0,
            timings: crate::configs::HubTimings::default(),
        }
    }

    #[test]
    fn profile_only_change_is_hot() {
        let a = sample("127.0.0.1", 8410);
        let mut b = sample("127.0.0.1", 8410);
        b.master_key = Some("x".into());
        assert!(!requires_restart(&a, &b));
    }

    #[test]
    fn port_change_needs_restart() {
        let a = sample("127.0.0.1", 8410);
        let b = sample("127.0.0.1", 8411);
        assert!(requires_restart(&a, &b));
    }

    #[test]
    fn store_path_change_needs_restart() {
        let a = sample("127.0.0.1", 8410);
        let mut b = sample("127.0.0.1", 8410);
        b.store_path = Some("other.db".into());
        assert!(requires_restart(&a, &b));
    }
}
