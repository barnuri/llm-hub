use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex, PoisonError};

use arc_swap::ArcSwap;
use dashmap::{DashMap, DashSet};

use crate::configs::HubConfig;
use crate::consts::MEDIA_FALLBACK_CACHE_ENTRIES;
use crate::ext::builtin::builtins;
use crate::ext::{CompleteCtx, ExtensionSet};
use crate::hub_runtime::HubRuntime;
use crate::schemas::extension_status::ExtensionStatus;
use crate::schemas::model_descriptor::ModelDescriptor;
use crate::schemas::model_descriptor_snapshot::ModelDescriptorSnapshot;
use crate::schemas::upstream_model::UpstreamModel;
use crate::services::attempt_outcomes::AttemptTracker;
use crate::services::cache_health::CacheHealth;
use crate::services::copilot_auto::CopilotAutoRouter;
use crate::services::copilot_betas::{self, UnsupportedBetas};
use crate::services::copilot_body_fields::{BodyField, UnsupportedBodyFields};
use crate::services::copilot_descriptions::CopilotDescriptions;
use crate::services::copilot_prices::CopilotPrices;
use crate::services::copilot_sessions::CopilotSessionCache;
use crate::services::credential_store::CredentialStore;
use crate::services::cutoffs::Cutoffs;
use crate::services::extension_toggles::{self, ExtensionToggles, ToggleError, ToggleTarget};
use crate::services::gh_cli::GhCli;
use crate::services::keep_warm::KeepWarm;
use crate::services::key_pool::KeyPool;
use crate::services::keyring_credential_store::KeyringCredentialStore;
use crate::services::listed_prices::ListedPrices;
use crate::services::live_feed::LiveFeed;
use crate::services::local_models::LocalModels;
use crate::services::local_serving::pool::LocalPool;
use crate::services::local_tuner::LocalTuner;
use crate::services::managed_process::ProcessManager;
use crate::services::media_fallback::MediaCache;
use crate::services::message_fields::MessageFields;
use crate::services::model_health::ModelHealth;
use crate::services::model_limits::{ModelLimit, ModelLimits};
use crate::services::notifications::dispatch::Notifier;
use crate::services::output_cap::OutputCaps;
use crate::services::pricing::PricingBook;
use crate::services::process_gh_cli::ProcessGhCli;
use crate::services::profile_usage::ProfileUsageCache;
use crate::services::selection_log::SelectionLog;
use crate::services::smart_auto_affinity::SmartAutoAffinity;
use crate::services::smart_auto_decisions::SmartAutoDecisionLog;
use crate::services::smart_auto_live::SmartAutoLive;
use crate::services::smart_auto_rules::SmartAutoRulesStore;
use crate::services::stats::{RequestOutcome, StatsRegistry};
use crate::services::store::{Store, now_ms, store_dir};
use crate::services::update_status::UpdateStatus;
use crate::services::upstream::build_clients;

pub struct CachedModels {
    pub payload: serde_json::Value,
}

struct Inner {
    config: ArcSwap<HubConfig>,
    clients: ArcSwap<HashMap<String, reqwest::Client>>,
    stats: StatsRegistry,
    live_feed: LiveFeed,
    store: Option<Arc<Store>>,
    /// SHA-256 hex hashes of enabled hub api keys, refreshed on CRUD.
    api_key_hashes: ArcSwap<HashSet<String>>,
    /// Short alias name -> concrete model id, loaded at startup and refreshed on CRUD.
    aliases: ArcSwap<HashMap<String, String>>,
    model_cache: ArcSwap<Option<Arc<CachedModels>>>,
    /// Rebuilt with the model list on every refresh, never per request.
    model_descriptors: ArcSwap<ModelDescriptorSnapshot>,
    /// `model_descriptors` plus the models their profile filters drop.
    all_model_descriptors: ArcSwap<ModelDescriptorSnapshot>,
    model_usage: ArcSwap<HashMap<String, u64>>,
    /// Verified solver passes and fails per model id, refreshed with the usage counts.
    model_verdicts: ArcSwap<HashMap<String, (u32, u32)>>,
    /// Bounded task/model outcome score, keyed by `(task_id, model)` with `\0` separator.
    task_model_scores: ArcSwap<HashMap<String, i8>>,
    /// Failures, error rates and speed of each model, written by the request path.
    model_health: ModelHealth,
    key_pool: KeyPool,
    /// Cost score (0 to 10) of each model from the price book, rebuilt with the model list.
    model_costs: ArcSwap<HashMap<String, u8>>,
    /// Price card of each model, rebuilt with the model list, so routing never rebuilds the book.
    model_prices: ArcSwap<HashMap<String, crate::configs::PriceCard>>,
    /// Peer metadata refreshed by the background model fan-out.
    peer_snapshots: DashMap<String, Arc<crate::services::peer::PeerSnapshot>>,
    /// profile name -> reachable, updated on every models fan-out.
    upstream_health: DashMap<String, bool>,
    /// Managed profiles stopped on purpose at the last models fan-out.
    idle_upstreams: dashmap::DashSet<String>,
    /// Copilot profile name -> advertised bare model id -> upstream entry.
    upstream_models: DashMap<String, Arc<HashMap<String, UpstreamModel>>>,
    /// Copilot profile name -> its usable raw `/models` entries, for Auto routing.
    copilot_catalogs: DashMap<String, Arc<Vec<serde_json::Value>>>,
    /// Set once the first models fan-out since startup has finished.
    first_refresh: tokio::sync::OnceCell<()>,
    /// Fired to trigger graceful shutdown (auto-update, env watcher, /api/restart).
    restart_notify: Arc<tokio::sync::Notify>,
    cutoffs: Arc<Cutoffs>,
    /// Durable status for scheduled and on-demand update checks.
    update_status: Arc<UpdateStatus>,
    /// Wakes the scheduler after the update schedule is changed through the API.
    update_schedule_notify: Arc<tokio::sync::Notify>,
    managed: Arc<ProcessManager>,
    /// The model processes of the `KIND=local` profiles.
    local_pool: Arc<LocalPool>,
    /// The downloads of the Local Models page.
    local_models: LocalModels,
    copilot_sessions: CopilotSessionCache,
    copilot_auto: CopilotAutoRouter,
    profile_usage: ProfileUsageCache,
    attempt_tracker: AttemptTracker,
    copilot_prices: CopilotPrices,
    listed_prices: ListedPrices,
    copilot_descriptions: CopilotDescriptions,
    /// Real prompt limits per Copilot model, shared with `copilot_auto`.
    model_limits: Arc<ModelLimits>,
    /// Request fields each Copilot profile rejected on `/v1/messages`.
    unsupported_body_fields: UnsupportedBodyFields,
    /// `anthropic-beta` values each Copilot profile rejected on `/v1/messages`.
    unsupported_betas: UnsupportedBetas,
    /// `<profile>/<upstream model>` keys that refused image input, learned from upstream rejections.
    vision_unsupported: DashSet<String>,
    /// `<profile>/<upstream model>/<endpoint>` keys a Copilot upstream refused as "no model endpoints available".
    refused_endpoints: DashSet<String>,
    /// Output-token caps learned from 400 replies, and the routing outcomes they caused.
    output_caps: OutputCaps,
    /// Message fields models refused, learned from 400 replies.
    message_fields: MessageFields,

    /// The texts media fallback made from media, most recently used first.
    media_cache: MediaCache,
    /// `<profile>/<upstream model>` -> the prompt limit an upstream 400 named in its message.
    rejected_prompt_limits: DashMap<String, u64>,
    smart_auto_affinity: SmartAutoAffinity,
    /// The bounded log of Smart Auto routes.
    smart_auto_decisions: SmartAutoDecisionLog,
    /// The selection history of Smart Auto and Copilot Auto dispatches.
    selection_log: SelectionLog,
    /// The user-editable Smart Auto include and exclude rules.
    smart_auto_rules: SmartAutoRulesStore,
    free_order: crate::services::free_order::FreeOrderStore,
    quota: crate::services::quota::QuotaStore,
    /// What the cheap probes learned about each model of a keyed free provider.
    model_probes: crate::services::model_probe::ProbeStore,
    /// Idle Copilot Claude streams kept warm with pings.
    keep_warm: Arc<KeepWarm>,
    /// The running extensions: `all_extensions` without what `extension_toggles` turns off.
    extensions: ArcSwap<ExtensionSet>,
    /// Built-in, library and rule extensions before toggles. Swapped whole when a rules file reloads.
    all_extensions: ArcSwap<ExtensionSet>,
    /// The extensions and rules turned off by the env or the UI.
    extension_toggles: ArcSwap<ExtensionToggles>,
    /// Serializes rebuilds of `extensions`, so a toggle and a rules reload never lose each other.
    extensions_lock: Mutex<()>,
    /// Prefill fits and apply locks of the local model tuner.
    local_tuner: Arc<LocalTuner>,
    /// The notifications inbox, mutes and sink delivery every source writes through.
    notifier: Arc<Notifier>,
    cache_health: CacheHealth,
    /// Where this hub reads its settings and writes its files.
    runtime: Arc<HubRuntime>,
    /// This hub's APM exporter, `None` when export is off.
    apm: Option<crate::services::apm::Sink>,
}

#[derive(Clone)]
pub struct AppState(Arc<Inner>);

impl AppState {
    /// Builds the state with the real keychain and gh, and the paths and variables of `runtime`.
    pub fn new_in(
        config: HubConfig,
        store: Option<Store>,
        runtime: HubRuntime,
    ) -> Result<AppState, String> {
        AppState::with_runtime(
            config,
            store,
            Arc::new(KeyringCredentialStore),
            Arc::new(ProcessGhCli),
            runtime,
        )
    }

    /// [`Self::new_in`] with the credential store and gh runner passed in, so
    /// tests never touch the real keychain or gh.
    #[cfg(test)]
    pub fn with_seams(
        config: HubConfig,
        store: Option<Store>,
        credentials: Arc<dyn CredentialStore>,
        gh: Arc<dyn GhCli>,
    ) -> Result<AppState, String> {
        AppState::with_runtime(config, store, credentials, gh, HubRuntime::process())
    }

    /// [`Self::with_seams`] with the paths and variables of `runtime`.
    #[allow(
        clippy::too_many_lines,
        reason = "one constructor wires every piece of state"
    )]
    pub fn with_runtime(
        config: HubConfig,
        store: Option<Store>,
        credentials: Arc<dyn CredentialStore>,
        gh: Arc<dyn GhCli>,
        runtime: HubRuntime,
    ) -> Result<AppState, String> {
        let clients = build_clients(&config)?;
        let copilot_profiles = config
            .profiles
            .iter()
            .filter(|p| p.copilot.is_some())
            .map(|p| p.name.as_str());
        let store = store.map(Arc::new);
        let model_limits = Arc::new(ModelLimits::load(
            store.as_deref(),
            copilot_profiles,
            now_ms(),
        ));
        let unsupported_body_fields = UnsupportedBodyFields::load(store.as_deref());
        // Image refusals learned in earlier runs are loaded once here, never read on the request path.
        let vision_unsupported = DashSet::new();
        if let Some(store) = store.as_deref() {
            match store.load_vision_refusals() {
                Ok(pairs) => {
                    for (profile, model) in pairs {
                        vision_unsupported.insert(format!("{profile}/{model}"));
                    }
                }
                Err(e) => tracing::warn!("cannot load the learned image refusals: {e}"),
            }
        }
        let selection_log = SelectionLog::open(store.clone());
        let update_status = Arc::new(UpdateStatus::load(store.as_ref()));
        let restart_notify = Arc::new(tokio::sync::Notify::new());
        let cutoffs = Arc::new(Cutoffs::new());
        cutoffs.parse_startup(config.cutoffs.as_deref())?;
        let notifier = Notifier::new(&config.notify, store.as_ref().map(Arc::clone));
        // The rules file lives in the runtime's rules folder, never in the working directory of an
        // embedded hub, so a test hub does not read the rules of the checkout it runs in.
        let free_order_dir = config.store_path.as_deref().map_or_else(
            || runtime.rules_dir().to_path_buf(),
            |path| store_dir(Some(path)),
        );
        let smart_auto_rules =
            SmartAutoRulesStore::open(&free_order_dir, config.smart_auto_rules_env.as_deref())?;
        let free_order = crate::services::free_order::FreeOrderStore::open(&free_order_dir)?;
        let quota = if config.store_path.is_some() || free_order_dir != std::path::Path::new(".") {
            crate::services::quota::QuotaStore::open(&free_order_dir)?
        } else {
            crate::services::quota::QuotaStore::in_memory()
        };
        let model_probes = crate::services::model_probe::ProbeStore::open(&free_order_dir)?;
        crate::services::smart_auto_benchmarks::SmartAutoBenchmarks::set_override_dir(
            &free_order_dir,
        );
        let extension_toggles =
            ExtensionToggles::load(&config.extensions_disabled, store.as_deref());
        let all_extensions = ExtensionSet::new(builtins());
        let extensions = all_extensions
            .filtered(&extension_toggles)
            .with_notifier(Arc::clone(&notifier));
        let timings = config.timings;
        let local_pool = Arc::new(LocalPool::new(&config, runtime.logs_dir()));
        let vars = runtime.load_vars();
        let local_models = LocalModels::new(&vars)?;
        let state = AppState(Arc::new(Inner {
            config: ArcSwap::from_pointee(config),
            clients: ArcSwap::from_pointee(clients),
            stats: StatsRegistry::default(),
            live_feed: LiveFeed::new(),
            store,
            api_key_hashes: ArcSwap::from_pointee(HashSet::new()),
            aliases: ArcSwap::from_pointee(HashMap::new()),
            model_cache: ArcSwap::from_pointee(None),
            model_descriptors: ArcSwap::from_pointee(ModelDescriptorSnapshot::default()),
            all_model_descriptors: ArcSwap::from_pointee(ModelDescriptorSnapshot::default()),
            model_usage: ArcSwap::from_pointee(HashMap::new()),
            model_verdicts: ArcSwap::from_pointee(HashMap::new()),
            task_model_scores: ArcSwap::from_pointee(HashMap::new()),
            model_health: ModelHealth::default(),
            key_pool: KeyPool::default(),
            model_costs: ArcSwap::from_pointee(HashMap::new()),
            model_prices: ArcSwap::from_pointee(HashMap::new()),
            peer_snapshots: DashMap::new(),
            upstream_health: DashMap::new(),
            idle_upstreams: dashmap::DashSet::new(),
            upstream_models: DashMap::new(),
            copilot_catalogs: DashMap::new(),
            first_refresh: tokio::sync::OnceCell::new(),
            restart_notify,
            cutoffs,
            update_status,
            update_schedule_notify: Arc::new(tokio::sync::Notify::new()),
            managed: Arc::new(ProcessManager::new(runtime.logs_dir(), timings)),
            local_pool,
            local_models,
            copilot_sessions: CopilotSessionCache::new(Arc::clone(&credentials), Arc::clone(&gh)),
            copilot_auto: CopilotAutoRouter::with_limits(Arc::clone(&model_limits)),
            profile_usage: ProfileUsageCache::new(credentials, gh),
            attempt_tracker: AttemptTracker::default(),
            copilot_prices: CopilotPrices::default(),
            listed_prices: ListedPrices::default(),
            copilot_descriptions: CopilotDescriptions::default(),
            model_limits,
            unsupported_body_fields,
            unsupported_betas: UnsupportedBetas::default(),
            vision_unsupported,
            refused_endpoints: DashSet::new(),
            output_caps: OutputCaps::default(),
            message_fields: MessageFields::default(),

            media_cache: MediaCache::new(MEDIA_FALLBACK_CACHE_ENTRIES),
            rejected_prompt_limits: DashMap::new(),
            smart_auto_affinity: SmartAutoAffinity::new(),
            smart_auto_decisions: SmartAutoDecisionLog::default(),
            selection_log,
            smart_auto_rules,
            free_order,
            quota,
            model_probes,
            keep_warm: Arc::new(KeepWarm::default()),
            extensions: ArcSwap::from_pointee(extensions),
            all_extensions: ArcSwap::from_pointee(all_extensions),
            extension_toggles: ArcSwap::from_pointee(extension_toggles),
            extensions_lock: Mutex::new(()),
            local_tuner: Arc::new(LocalTuner::default()),
            notifier,
            cache_health: CacheHealth::default(),
            apm: crate::services::apm::Sink::from_vars(&vars),
            runtime: Arc::new(runtime),
        }));
        state.refresh_api_key_hashes();
        state.refresh_aliases();
        Ok(state)
    }

    /// This hub's APM exporter, when export is on.
    pub fn apm(&self) -> Option<crate::services::apm::Sink> {
        self.0.apm.clone()
    }

    /// The paths and variables this hub runs with.
    pub fn runtime(&self) -> &HubRuntime {
        &self.0.runtime
    }

    pub fn config(&self) -> Arc<HubConfig> {
        self.0.config.load_full()
    }

    /// Swaps in a new config and rebuilds the client pool atomically —
    /// in-flight requests keep the clients they already cloned.
    pub fn swap_config(&self, config: HubConfig) -> Result<(), String> {
        let clients = build_clients(&config)?;
        self.0.clients.store(Arc::new(clients));
        self.0.managed.reconcile(&config);
        self.0.local_pool.reconcile(&config);
        self.0.copilot_sessions.reconcile(&config);
        self.0.profile_usage.reconcile(&config);
        self.0.notifier.reconfigure(&config.notify);
        let is_copilot = |name: &String| {
            config
                .profiles
                .iter()
                .any(|p| p.name == *name && p.copilot.is_some())
        };
        self.0.upstream_models.retain(|name, _| is_copilot(name));
        self.0.copilot_catalogs.retain(|name, _| is_copilot(name));
        if self.config().extensions_disabled != config.extensions_disabled {
            let _guard = self.lock_extensions();
            let toggles = self
                .0
                .extension_toggles
                .load()
                .with_env(&config.extensions_disabled);
            self.0.extension_toggles.store(Arc::new(toggles));
            self.rebuild_extensions();
        }
        self.0.config.store(Arc::new(config));
        Ok(())
    }

    pub fn client(&self, profile: &str) -> Option<reqwest::Client> {
        self.0.clients.load().get(profile).cloned()
    }

    pub(crate) fn model_usage(&self) -> Arc<HashMap<String, u64>> {
        self.0.model_usage.load_full()
    }

    pub(crate) fn set_model_usage(&self, usage: HashMap<String, u64>) {
        self.0.model_usage.store(Arc::new(usage));
    }

    /// Verified solver `(passes, fails)` per model id, without `[1m]`.
    pub(crate) fn model_verdicts(&self) -> Arc<HashMap<String, (u32, u32)>> {
        self.0.model_verdicts.load_full()
    }

    pub(crate) fn set_model_verdicts(&self, verdicts: HashMap<String, (u32, u32)>) {
        self.0.model_verdicts.store(Arc::new(verdicts));
    }

    pub(crate) fn task_model_scores(&self) -> Arc<HashMap<String, i8>> {
        self.0.task_model_scores.load_full()
    }

    pub(crate) fn set_task_model_scores(&self, scores: HashMap<String, i8>) {
        self.0.task_model_scores.store(Arc::new(scores));
    }

    pub fn stats(&self) -> &StatsRegistry {
        &self.0.stats
    }

    /// Records a finished request in the stats, then runs the extensions' `complete` phase.
    /// `request_state` is the typed data the request's extensions stored, when there is any.
    pub fn record_outcome(
        &self,
        outcome: &RequestOutcome,
        request_state: Option<&Arc<axum::http::Extensions>>,
    ) {
        self.0.stats.record(outcome);
        self.0.notifier.note_error(outcome);
        if let Some(notification) = self.0.cache_health.observe(outcome, || self.pricing_book())
            && self.config().notify.cache_enabled
        {
            self.0.notifier.notify(notification);
        }
        self.extensions()
            .complete(&CompleteCtx::new(outcome, request_state));
    }

    pub fn extensions(&self) -> Arc<ExtensionSet> {
        self.0.extensions.load_full()
    }

    /// Stores `extensions` as the full set and runs it without what the toggles turn off.
    pub fn set_extensions(&self, extensions: ExtensionSet) {
        let _guard = self.lock_extensions();
        self.0.all_extensions.store(Arc::new(extensions));
        self.rebuild_extensions();
    }

    /// Every extension and rule, with whether it runs and what turned it off.
    pub(crate) fn extension_statuses(&self) -> Vec<ExtensionStatus> {
        extension_toggles::statuses(
            &self.0.all_extensions.load(),
            &self.0.extension_toggles.load(),
        )
    }

    /// Turns an extension or a rule on or off from the UI, saves the choice and rebuilds the set.
    ///
    /// # Errors
    /// [`ToggleError::Unknown`] for a name the set lacks, [`ToggleError::SetByEnv`] for a name
    /// the env turns off, and [`ToggleError::Store`] when the save fails.
    pub(crate) fn toggle_extension(
        &self,
        target: ToggleTarget,
        name: &str,
        enabled: bool,
    ) -> Result<(), ToggleError> {
        let _guard = self.lock_extensions();
        if !extension_toggles::knows(&self.0.all_extensions.load(), target, name) {
            return Err(ToggleError::Unknown(name.to_owned()));
        }
        let toggles =
            self.0
                .extension_toggles
                .load()
                .toggled(target, name, enabled, self.store())?;
        self.0.extension_toggles.store(Arc::new(toggles));
        self.rebuild_extensions();
        Ok(())
    }

    fn lock_extensions(&self) -> std::sync::MutexGuard<'_, ()> {
        self.0
            .extensions_lock
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }

    /// Filters the full set by the toggles into the running set. The caller holds the lock.
    fn rebuild_extensions(&self) {
        let running = self
            .0
            .all_extensions
            .load()
            .filtered(&self.0.extension_toggles.load())
            .with_notifier(Arc::clone(&self.0.notifier));
        self.0.extensions.store(Arc::new(running));
    }

    pub fn live_feed(&self) -> &LiveFeed {
        &self.0.live_feed
    }

    pub fn publish_live(&self, outcome: &RequestOutcome) {
        self.0.live_feed.publish(outcome, || self.pricing_book());
    }

    /// The local model tuner's prefill fits and apply locks.
    pub fn local_tuner(&self) -> &Arc<LocalTuner> {
        &self.0.local_tuner
    }

    /// The notifications inbox and dispatcher.
    #[allow(dead_code, reason = "Smart Auto and the request warning call it next")]
    pub(crate) fn cache_health(&self) -> &CacheHealth {
        &self.0.cache_health
    }

    pub fn notifier(&self) -> &Arc<Notifier> {
        &self.0.notifier
    }

    pub fn store(&self) -> Option<&Store> {
        self.0.store.as_deref()
    }

    pub fn api_key_hashes(&self) -> Arc<HashSet<String>> {
        self.0.api_key_hashes.load_full()
    }

    pub fn refresh_api_key_hashes(&self) {
        let Some(store) = self.store() else {
            return;
        };
        match store.list_api_keys() {
            Ok(keys) => {
                let hashes = keys
                    .into_iter()
                    .filter(|k| k.enabled)
                    .map(|k| k.key_hash)
                    .collect();
                self.0.api_key_hashes.store(Arc::new(hashes));
            }
            Err(e) => tracing::warn!("failed to refresh api key cache: {e}"),
        }
    }

    pub fn aliases(&self) -> Arc<HashMap<String, String>> {
        self.0.aliases.load_full()
    }

    /// The concrete model id `raw` names when it is an alias, with its window suffix moved
    /// to the target.
    pub fn resolve_alias(&self, raw: &str) -> Option<String> {
        let aliases = self.0.aliases.load();
        crate::services::aliases::resolve_request(&aliases, raw)
    }

    pub fn refresh_aliases(&self) {
        let Some(store) = self.store() else {
            self.0.aliases.store(Arc::new(HashMap::new()));
            return;
        };
        match store.list_aliases() {
            Ok(rows) => {
                let aliases = rows
                    .into_iter()
                    .map(|alias| (alias.name, alias.target))
                    .collect();
                self.0.aliases.store(Arc::new(aliases));
            }
            Err(e) => tracing::warn!("failed to refresh alias cache: {e}"),
        }
    }

    pub fn model_cache(&self) -> Option<Arc<CachedModels>> {
        self.0.model_cache.load().as_ref().clone()
    }

    pub fn set_model_cache(&self, payload: serde_json::Value) {
        let cached = CachedModels { payload };
        self.0.model_cache.store(Arc::new(Some(Arc::new(cached))));
    }

    pub fn clear_model_cache(&self) {
        self.0.model_cache.store(Arc::new(None));
    }

    /// The descriptors from the last model refresh. Empty before the first one.
    pub fn model_descriptors(&self) -> Arc<ModelDescriptorSnapshot> {
        self.0.model_descriptors.load_full()
    }

    /// The descriptors of the last refresh, including the models profile filters drop.
    pub fn all_model_descriptors(&self) -> Arc<ModelDescriptorSnapshot> {
        self.0.all_model_descriptors.load_full()
    }

    /// The pool Smart Auto selects from, with or without the profile filters.
    pub fn smart_auto_descriptors(
        &self,
        use_profile_filters: bool,
    ) -> Arc<ModelDescriptorSnapshot> {
        if use_profile_filters {
            self.model_descriptors()
        } else {
            self.all_model_descriptors()
        }
    }

    /// Swaps in the descriptors a model refresh built, and the cost scores they price to.
    /// Readers keep the snapshot they loaded.
    /// A model its profile filters out is kept only for Smart Auto with `use_profile_filters` off.
    pub fn set_model_descriptors(&self, descriptors: Vec<ModelDescriptor>) {
        let config = self.config();
        let kept: Vec<ModelDescriptor> = descriptors
            .iter()
            .filter(|descriptor| !config.excludes_qualified(&descriptor.qualified_id))
            .cloned()
            .collect();
        let book = self.pricing_book();
        let ids = || {
            descriptors
                .iter()
                .map(|descriptor| descriptor.qualified_id.as_str())
        };
        let costs = SmartAutoLive::cost_scores(&book, ids());
        self.0.model_costs.store(Arc::new(costs));
        let prices = SmartAutoLive::price_cards(&book, ids());
        self.0.model_prices.store(Arc::new(prices));
        let dropped = kept.len() < descriptors.len();
        let all = Arc::new(ModelDescriptorSnapshot::new(descriptors));
        let filtered = if dropped {
            Arc::new(ModelDescriptorSnapshot::new(kept))
        } else {
            Arc::clone(&all)
        };
        self.0.all_model_descriptors.store(all);
        self.0.model_descriptors.store(filtered);
    }

    /// Cost score (0 dearest, 10 free) of each priced model.
    pub fn model_costs(&self) -> Arc<HashMap<String, u8>> {
        self.0.model_costs.load_full()
    }

    /// Price card of each model in the last model list.
    pub fn model_prices(&self) -> Arc<HashMap<String, crate::configs::PriceCard>> {
        self.0.model_prices.load_full()
    }

    /// Failures, error rates and speed measured on the request path.
    pub fn model_health(&self) -> &ModelHealth {
        &self.0.model_health
    }

    /// Round-robin and cooldown record of the keys of profiles that have more than one.
    pub fn key_pool(&self) -> &KeyPool {
        &self.0.key_pool
    }

    pub fn set_upstream_models(&self, profile: &str, models: HashMap<String, UpstreamModel>) {
        self.0
            .upstream_models
            .insert(profile.to_string(), Arc::new(models));
    }

    /// `None` when the profile has no catalog or never listed `bare`.
    pub fn upstream_model(&self, profile: &str, bare: &str) -> Option<UpstreamModel> {
        self.0
            .upstream_models
            .get(profile)
            .and_then(|models| models.get(bare).cloned())
    }

    /// False until a catalog for `profile` was fetched or restored from the store.
    pub fn has_upstream_models(&self, profile: &str) -> bool {
        self.0.upstream_models.contains_key(profile)
    }

    /// Swaps in a freshly fetched Copilot catalog and saves it to the store.
    /// Unchanged entries skip both, so a steady refresh never writes to disk.
    pub fn update_copilot_catalog(
        &self,
        profile: &str,
        entries: Vec<serde_json::Value>,
        models: HashMap<String, UpstreamModel>,
    ) {
        let unchanged = self.has_upstream_models(profile)
            && self
                .0
                .copilot_catalogs
                .get(profile)
                .is_some_and(|current| **current == entries);
        if unchanged {
            return;
        }
        if let Some(store) = self.store()
            && let Err(e) = store.save_model_catalog(profile, &entries)
        {
            tracing::warn!(profile, "cannot save the model catalog: {e}");
        }
        self.set_upstream_models(profile, models);
        self.set_copilot_catalog(profile, entries);
    }

    pub fn set_copilot_catalog(&self, profile: &str, entries: Vec<serde_json::Value>) {
        self.0
            .copilot_catalogs
            .insert(profile.to_string(), Arc::new(entries));
    }

    /// Empty when the profile's models were never fetched.
    pub fn copilot_catalog(&self, profile: &str) -> Arc<Vec<serde_json::Value>> {
        self.0
            .copilot_catalogs
            .get(profile)
            .map(|entries| Arc::clone(&entries))
            .unwrap_or_default()
    }

    pub fn first_refresh(&self) -> &tokio::sync::OnceCell<()> {
        &self.0.first_refresh
    }

    pub fn copilot_auto(&self) -> &CopilotAutoRouter {
        &self.0.copilot_auto
    }

    pub fn model_limits(&self) -> &ModelLimits {
        &self.0.model_limits
    }

    /// The Smart Auto model pins, shared by every request.
    pub fn smart_auto_affinity(&self) -> &SmartAutoAffinity {
        &self.0.smart_auto_affinity
    }

    /// The bounded log of Smart Auto routes.
    pub fn smart_auto_decisions(&self) -> &SmartAutoDecisionLog {
        &self.0.smart_auto_decisions
    }

    /// What the hub knows about the quota of each provider key and model.
    pub fn quota(&self) -> &crate::services::quota::QuotaStore {
        &self.0.quota
    }

    /// The saved order of the free providers.
    pub fn free_order(&self) -> &crate::services::free_order::FreeOrderStore {
        &self.0.free_order
    }

    /// The probe verdicts on the models of the keyed free providers.
    pub fn model_probes(&self) -> &crate::services::model_probe::ProbeStore {
        &self.0.model_probes
    }

    /// The Smart Auto include and exclude rules, read at startup and on each save.
    pub fn smart_auto_rules(&self) -> &SmartAutoRulesStore {
        &self.0.smart_auto_rules
    }

    pub fn keep_warm(&self) -> &Arc<KeepWarm> {
        &self.0.keep_warm
    }

    /// The selection history that Smart Auto and Copilot Auto dispatches are recorded in.
    pub fn selection_log(&self) -> &SelectionLog {
        &self.0.selection_log
    }

    /// Learns `model`'s prompt limit from a Copilot rejection body. A changed
    /// limit is logged and saved to the store off the calling task.
    pub fn learn_prompt_limit(&self, profile: &str, model: &str, error_body: &[u8]) {
        let Some(limit) = ModelLimits::limit_from_error(error_body) else {
            return;
        };
        let Some((entry, previous)) = self.0.model_limits.learn(profile, model, limit, now_ms())
        else {
            return;
        };
        let previous = previous.map_or_else(|| "unknown".to_string(), |p| p.to_string());
        tracing::info!(
            "profile {profile}: Copilot model {model} allows {limit} prompt tokens (was {previous})"
        );
        if self.store().is_some() {
            let state = self.clone();
            let (profile, model) = (profile.to_string(), model.to_string());
            tokio::task::spawn_blocking(move || state.save_prompt_limit(&profile, &model, &entry));
        }
    }

    /// Learns a lower bound of `model`'s prompt limit from a successful reply that reported
    /// `prompt_tokens`. `floor` is the limit Copilot's listing gives. Saved off the calling task.
    pub fn observe_prompt_tokens(
        &self,
        profile: &str,
        model: &str,
        prompt_tokens: u64,
        floor: Option<u64>,
    ) {
        let Some((entry, previous)) =
            self.0
                .model_limits
                .observe(profile, model, prompt_tokens, floor, now_ms())
        else {
            return;
        };
        let previous = previous.map_or_else(|| "unknown".to_string(), |p| p.to_string());
        tracing::info!(
            "profile {profile}: Copilot model {model} accepted {prompt_tokens} prompt tokens (was {previous})"
        );
        if self.store().is_some() {
            let state = self.clone();
            let (profile, model) = (profile.to_string(), model.to_string());
            tokio::task::spawn_blocking(move || state.save_prompt_limit(&profile, &model, &entry));
        }
    }

    /// Whether `model` on `profile` refused image input before. Loaded from the store at startup, then held in memory.
    pub fn vision_unsupported(&self, profile: &str, model: &str) -> bool {
        self.0
            .vision_unsupported
            .contains(&format!("{profile}/{model}"))
    }

    /// Whether `model` on `profile` refused `endpoint` before, so requests go to another endpoint.
    pub fn endpoint_refused(&self, profile: &str, model: &str, endpoint: &str) -> bool {
        self.0
            .refused_endpoints
            .contains(&format!("{profile}/{model}/{endpoint}"))
    }

    /// Records that `model` on `profile` refused `endpoint`, and returns whether it is new.
    /// Held in memory: a restart relearns it once.
    pub fn learn_endpoint_refused(&self, profile: &str, model: &str, endpoint: &str) -> bool {
        let new = self
            .0
            .refused_endpoints
            .insert(format!("{profile}/{model}/{endpoint}"));
        if new {
            tracing::info!(
                "profile {profile}: model {model} refuses {endpoint}; requests go to another endpoint"
            );
        }
        new
    }

    /// The message fields models refused.
    pub fn message_fields(&self) -> &MessageFields {
        &self.0.message_fields
    }

    /// The output-token caps models taught the hub.
    pub fn output_caps(&self) -> &OutputCaps {
        &self.0.output_caps
    }

    /// The texts media fallback made from media, held in memory.
    pub(crate) fn media_cache(&self) -> &MediaCache {
        &self.0.media_cache
    }

    /// Records that `model` on `profile` refused image input, so later image requests skip it.
    /// A new refusal is logged once and saved to the store off the calling task.
    pub fn learn_vision_unsupported(&self, profile: &str, model: &str) {
        if self
            .0
            .vision_unsupported
            .insert(format!("{profile}/{model}"))
        {
            tracing::info!(
                "profile {profile}: model {model} refuses image input; image requests skip it"
            );
            if self.store().is_some() {
                let state = self.clone();
                let (profile, model) = (profile.to_string(), model.to_string());
                tokio::task::spawn_blocking(move || {
                    if let Some(store) = state.store()
                        && let Err(e) = store.save_vision_refusal(&profile, &model, now_ms())
                    {
                        tracing::warn!(profile, model, "cannot save the image refusal: {e}");
                    }
                });
            }
        }
    }

    /// Records the prompt limit a 400 body names for `model` on `profile`. Held in memory until restart.
    pub fn learn_rejected_prompt_limit(&self, profile: &str, model: &str, body: &[u8]) {
        let Some(limit) = ModelLimits::limit_from_rejection(body) else {
            return;
        };
        let previous = self
            .0
            .rejected_prompt_limits
            .insert(format!("{profile}/{model}"), limit);
        if previous != Some(limit) {
            tracing::info!(
                "profile {profile}: model {model} rejects prompts over {limit} tokens; larger requests skip it"
            );
        }
    }

    /// The prompt limit a rejection taught for `model` on `profile`, if any.
    pub fn rejected_prompt_limit(&self, profile: &str, model: &str) -> Option<u64> {
        self.0
            .rejected_prompt_limits
            .get(&format!("{profile}/{model}"))
            .map(|limit| *limit)
    }

    /// The request fields `profile`'s Copilot upstream rejects.
    pub fn unsupported_body_fields(&self, profile: &str) -> Arc<Vec<BodyField>> {
        self.0.unsupported_body_fields.for_profile(profile)
    }

    /// Records the fields a Copilot rejection named. Each new field is logged
    /// once and saved to the store off the calling task.
    pub fn learn_unsupported_body_fields(&self, profile: &str, fields: &[BodyField]) {
        let new = self.0.unsupported_body_fields.learn(profile, fields);
        if new.is_empty() {
            return;
        }
        let stored: Vec<String> = new.iter().map(BodyField::stored).collect();
        for field in &stored {
            tracing::info!(
                "profile {profile}: Copilot rejects the request field {field}; the hub strips it from now on"
            );
        }
        if self.store().is_some() {
            let state = self.clone();
            let profile = profile.to_string();
            tokio::task::spawn_blocking(move || {
                let learned_at = now_ms();
                for field in &stored {
                    if let Some(store) = state.store()
                        && let Err(e) =
                            store.save_unsupported_body_field(&profile, field, learned_at)
                    {
                        tracing::warn!(
                            profile,
                            field,
                            "cannot save the unsupported body field: {e}"
                        );
                    }
                }
            });
        }
    }

    /// Removes the `anthropic-beta` values `profile`'s upstream rejected from `headers`.
    pub fn drop_unsupported_betas(&self, profile: &str, headers: &mut axum::http::HeaderMap) {
        copilot_betas::drop_from(headers, &self.0.unsupported_betas.for_profile(profile));
    }

    /// Records the betas a Copilot rejection named. Each new beta is logged once.
    pub fn learn_unsupported_betas(&self, profile: &str, betas: &[String]) {
        for beta in self.0.unsupported_betas.learn(profile, betas) {
            tracing::info!(
                "profile {profile}: Copilot rejects the beta {beta}; the hub drops it from now on"
            );
        }
    }

    fn save_prompt_limit(&self, profile: &str, model: &str, entry: &ModelLimit) {
        if let Some(store) = self.store()
            && let Err(e) = store.save_model_limit(profile, model, entry)
        {
            tracing::warn!(profile, model, "cannot save the prompt limit: {e}");
        }
    }

    pub fn managed(&self) -> &Arc<ProcessManager> {
        &self.0.managed
    }

    pub fn local_pool(&self) -> &Arc<LocalPool> {
        &self.0.local_pool
    }

    /// The downloads of the Local Models page.
    pub(crate) fn local_models(&self) -> &LocalModels {
        &self.0.local_models
    }

    pub fn copilot_sessions(&self) -> &CopilotSessionCache {
        &self.0.copilot_sessions
    }

    pub fn profile_usage(&self) -> &ProfileUsageCache {
        &self.0.profile_usage
    }

    pub fn attempt_tracker(&self) -> &AttemptTracker {
        &self.0.attempt_tracker
    }

    pub fn copilot_prices(&self) -> &CopilotPrices {
        &self.0.copilot_prices
    }

    pub fn listed_prices(&self) -> &ListedPrices {
        &self.0.listed_prices
    }

    pub fn copilot_descriptions(&self) -> &CopilotDescriptions {
        &self.0.copilot_descriptions
    }

    /// Rates from the current config, the last fetched Copilot price table and the prices upstreams list.
    pub fn pricing_book(&self) -> PricingBook {
        PricingBook::from_hub(&self.config())
            .with_copilot_prices(self.copilot_prices().snapshot())
            .with_listed_prices(self.listed_prices().snapshot())
    }

    pub fn restart_notify(&self) -> Arc<tokio::sync::Notify> {
        Arc::clone(&self.0.restart_notify)
    }

    /// The runtime cutoff registry.
    #[must_use]
    pub fn cutoffs(&self) -> &Arc<Cutoffs> {
        &self.0.cutoffs
    }

    /// The status shared by scheduled and on-demand update checks.
    pub fn update_status(&self) -> &Arc<UpdateStatus> {
        &self.0.update_status
    }

    /// Wakes the updater after a schedule change.
    pub fn update_schedule_notify(&self) -> Arc<tokio::sync::Notify> {
        Arc::clone(&self.0.update_schedule_notify)
    }

    /// Sets the health flag of `profile`. A flip to unhealthy, or back to healthy, notifies with `reason`.
    pub fn set_upstream_health(&self, profile: &str, healthy: bool, reason: &str) {
        self.0.idle_upstreams.remove(profile);
        self.0.upstream_health.insert(profile.to_string(), healthy);
        self.0.notifier.note_health(profile, healthy, reason);
    }

    /// Marks a managed profile as stopped on purpose: neither healthy nor unhealthy.
    pub fn set_upstream_idle(&self, profile: &str) {
        self.0.upstream_health.remove(profile);
        self.0.idle_upstreams.insert(profile.to_string());
    }

    pub fn is_upstream_idle(&self, profile: &str) -> bool {
        self.0.idle_upstreams.contains(profile)
    }

    pub fn peer_snapshot(&self, profile: &str) -> Option<Arc<crate::services::peer::PeerSnapshot>> {
        self.0
            .peer_snapshots
            .get(profile)
            .map(|entry| Arc::clone(&entry))
    }

    pub fn set_peer_snapshot(&self, profile: &str, snapshot: crate::services::peer::PeerSnapshot) {
        self.0
            .peer_snapshots
            .insert(profile.to_string(), Arc::new(snapshot));
    }

    pub fn peer_policy(
        &self,
        profile: &str,
        model: &str,
    ) -> Option<crate::services::data_policy::DataPolicy> {
        self.peer_snapshot(profile)
            .map(|snapshot| snapshot.policy_for(model))
    }

    pub fn upstream_health(&self) -> HashMap<String, bool> {
        self.0
            .upstream_health
            .iter()
            .map(|e| (e.key().clone(), *e.value()))
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn descriptor(qualified_id: &str) -> ModelDescriptor {
        ModelDescriptor::for_test(qualified_id)
    }

    fn snapshot() -> ModelDescriptorSnapshot {
        ModelDescriptorSnapshot::new(vec![
            descriptor("copilot/claude-opus-5-5"),
            descriptor("llmgw/bedrock/claude-opus-5"),
        ])
    }

    #[test]
    fn get_finds_a_qualified_id_with_or_without_the_1m_alias() {
        let snapshot = snapshot();
        assert_eq!(snapshot.len(), 2);
        let plain = snapshot.get("copilot/claude-opus-5-5").unwrap();
        assert_eq!(plain.profile, "copilot");
        assert_eq!(snapshot.get("copilot/claude-opus-5-5[1m]"), Some(plain));
        assert_eq!(snapshot.get("copilot/claude-opus-5.5"), None);
        assert_eq!(snapshot.get("copilot/unknown"), None);
    }

    #[test]
    fn for_model_joins_profile_and_bare_id() {
        let snapshot = snapshot();
        assert_eq!(
            snapshot
                .for_model("llmgw", "bedrock/claude-opus-5[1M]")
                .map(|d| d.qualified_id.as_str()),
            Some("llmgw/bedrock/claude-opus-5")
        );
        assert_eq!(snapshot.for_model("copilot", "bedrock/claude-opus-5"), None);
    }

    #[test]
    fn notifier_and_tuner_follow_the_config() {
        use crate::schemas::notification::{
            Notification, NotificationKind, NotificationSeverity, NotificationStatus,
        };
        use crate::services::fake_gh_cli::FakeGhCli;
        use crate::services::gh_cli::GhOutcome;
        use crate::services::memory_credential_store::MemoryCredentialStore;

        let vars = |notifications: &str| {
            [
                ("LLM_HUB_PROFILES", "local"),
                ("LLM_HUB_LOCAL_BASE_URL", "http://127.0.0.1:9"),
                ("LLM_HUB_NOTIFICATIONS", notifications),
            ]
            .into_iter()
            .map(|(key, value)| (key.to_owned(), value.to_owned()))
            .collect::<HashMap<String, String>>()
        };
        let state = AppState::with_seams(
            HubConfig::from_map(&vars("true")).unwrap(),
            None,
            Arc::new(MemoryCredentialStore::default()),
            Arc::new(FakeGhCli::new(GhOutcome::NotInstalled)),
        )
        .unwrap();
        let notification = Notification {
            id: "n".into(),
            kind: NotificationKind::Custom,
            source: "api".into(),
            severity: NotificationSeverity::Warning,
            title: "t".into(),
            body: "b".into(),
            profile: None,
            model: None,
            rule: None,
            diff: None,
            actions: Notification::default_actions(NotificationKind::Custom),
            status: NotificationStatus::Pending,
            created_ms: 1,
            updated_ms: 1,
            result: None,
            muted: false,
        };
        assert!(state.notifier().notify(notification.clone()).is_some());
        assert_eq!(state.local_tuner().prefill_refusal("local/m", 1, 1), None);
        state
            .swap_config(HubConfig::from_map(&vars("false")).unwrap())
            .unwrap();
        assert!(state.notifier().notify(notification).is_none());
    }

    #[test]
    fn later_descriptor_with_the_same_id_replaces_the_earlier_one() {
        let mut replacement = descriptor("copilot/gpt-9");
        replacement.chat = false;
        let snapshot = ModelDescriptorSnapshot::new(vec![descriptor("copilot/gpt-9"), replacement]);
        assert_eq!(snapshot.iter().count(), 1);
        assert!(!snapshot.get("copilot/gpt-9").unwrap().chat);
    }

    fn toggle_state(env: &[(&str, &str)], store: Option<Store>) -> AppState {
        use crate::services::fake_gh_cli::FakeGhCli;
        use crate::services::gh_cli::GhOutcome;
        use crate::services::memory_credential_store::MemoryCredentialStore;

        let vars: HashMap<String, String> = env
            .iter()
            .map(|(key, value)| ((*key).to_owned(), (*value).to_owned()))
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
    fn an_embedded_hub_reads_its_rules_from_its_own_folder() {
        use crate::services::fake_gh_cli::FakeGhCli;
        use crate::services::gh_cli::GhOutcome;
        use crate::services::memory_credential_store::MemoryCredentialStore;

        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("smart-auto-rules.json"),
            r#"{"exclude":["*from-the-runtime-folder*"]}"#,
        )
        .unwrap();
        let vars = HashMap::new();
        let state = AppState::with_runtime(
            HubConfig::from_map(&vars).unwrap(),
            None,
            Arc::new(MemoryCredentialStore::default()),
            Arc::new(FakeGhCli::new(GhOutcome::NotInstalled)),
            HubRuntime::in_dir(dir.path(), vars),
        )
        .unwrap();

        let rules = state.smart_auto_rules().current();
        assert_eq!(rules.rules.exclude, ["*from-the-runtime-folder*"]);
    }

    #[test]
    fn the_env_filters_the_set_at_startup_and_on_every_rebuild() {
        let state = toggle_state(
            &[("LLM_HUB_EXTENSIONS_DISABLED", "upstream-*,rules:tag")],
            None,
        );
        assert!(!state.extensions().names().contains(&"upstream-limits"));

        state.set_extensions(crate::services::extension_toggles::sample_set());

        let running = state.extensions();
        assert_eq!(running.names().len(), 7);
        assert_eq!(state.extension_statuses().len(), 9);
        let statuses = state.extension_statuses();
        let rules = statuses[7].rules.as_ref().unwrap();
        assert!(rules.iter().any(|rule| rule.name == "tag" && !rule.enabled));
    }

    #[test]
    fn a_toggle_rebuilds_the_set_and_re_enabling_restores_it() {
        let state = toggle_state(&[("LLM_HUB_EXTENSIONS_DISABLED", "rules:trial")], None);
        state.set_extensions(crate::services::extension_toggles::sample_set());

        state
            .toggle_extension(ToggleTarget::Extension, "team-gate", false)
            .unwrap();
        assert!(!state.extensions().names().contains(&"team-gate"));
        state
            .toggle_extension(ToggleTarget::Extension, "team-gate", true)
            .unwrap();
        assert!(state.extensions().names().contains(&"team-gate"));

        assert_eq!(
            state.toggle_extension(ToggleTarget::Rule, "nope", false),
            Err(ToggleError::Unknown("nope".into()))
        );
        assert_eq!(
            state.toggle_extension(ToggleTarget::Rule, "trial", true),
            Err(ToggleError::SetByEnv("trial".into()))
        );
    }

    #[test]
    fn ui_toggles_survive_a_rebuilt_state_on_the_same_store() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("hub.json");
        let open = || Store::open("json", path.to_str()).unwrap();
        let first = toggle_state(&[], Some(open()));
        first
            .toggle_extension(ToggleTarget::Extension, "upstream-limits", false)
            .unwrap();
        drop(first);

        let second = toggle_state(&[], Some(open()));

        assert!(!second.extensions().names().contains(&"upstream-limits"));
        assert_eq!(second.extensions().names().len(), 5);
    }

    #[test]
    fn recorded_outcomes_mark_a_broken_cache_and_notify_unless_cache_alerts_are_off() {
        for (enabled, notified) in [("true", 1), ("false", 0)] {
            let state = toggle_state(
                &[
                    ("LLM_HUB_NOTIFY_CACHE", enabled),
                    ("LLM_HUB_NOTIFY_DESKTOP", "false"),
                    ("LLM_HUB_PROFILES", "demo"),
                    ("LLM_HUB_DEMO_BASE_URL", "http://127.0.0.1:9"),
                    ("LLM_HUB_DEMO_MODEL_PRICES", "model:10/20/1"),
                ],
                None,
            );
            for turn in 1..=6 {
                state.record_outcome(
                    &RequestOutcome {
                        profile: "demo".to_owned(),
                        model_key: "demo/model".to_owned(),
                        status: 200,
                        ts_ms: turn * 1000,
                        tokens_in: 100_000,
                        uncached_input_tokens: Some(100_000),
                        worker: Some("worker".to_owned()),
                        ..RequestOutcome::default()
                    },
                    None,
                );
            }

            assert!(state.cache_health().is_broken("demo/model", 7000));
            let listed = state.notifier().list();
            let cache = listed.iter().filter(|n| n.source == "cache").count();
            assert_eq!(cache, notified, "LLM_HUB_NOTIFY_CACHE={enabled}");
        }
    }

    #[test]
    fn a_changed_env_list_refilters_the_running_set() {
        let state = toggle_state(&[], None);
        assert_eq!(state.extensions().names().len(), 6);

        state
            .swap_config(
                HubConfig::from_map(
                    &[("LLM_HUB_EXTENSIONS_DISABLED".to_owned(), "*".to_owned())]
                        .into_iter()
                        .collect(),
                )
                .unwrap(),
            )
            .unwrap();

        assert!(state.extensions().names().is_empty());
        assert_eq!(state.extension_statuses().len(), 6);
    }
}
