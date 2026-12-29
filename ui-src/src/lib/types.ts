/** USD per 1M tokens. */
export interface HubPriceRates {
  readonly input_usd_per_1m: number;
  readonly output_usd_per_1m: number;
  readonly cache_read_usd_per_1m: number;
  readonly cache_write_usd_per_1m: number;
}

/** Rates for a prompt strictly above `threshold_tokens`. */
export interface HubLongContextPrice extends HubPriceRates {
  readonly threshold_tokens: number;
}

/** USD per 1M tokens, from `llm_hub_price` on a `/v1/models` entry. All zero for a local model. */
export interface HubModelPrice extends HubPriceRates {
  readonly long_context?: HubLongContextPrice;
}

export type LocalEngine = "llama" | "mistralrs";

export interface HubModel {
  readonly id: string;
  readonly display_name?: string;
  readonly description?: string;
  readonly auto_tier?: AutoTier;
  readonly llm_hub_price?: HubModelPrice;
  readonly engine?: LocalEngine;
  /** The model's profile excludes it (`exclude_models`). Only `/v1/models?include_excluded=true` lists it. */
  readonly llm_hub_excluded?: boolean;
  /** True for a model alias: `id` is the short name and `llm_hub_alias_target` is the model it resolves to. */
  readonly llm_hub_alias?: boolean;
  readonly llm_hub_alias_target?: string;
}

export interface ProfileRow {
  readonly name: string;
  /** Optional UI label; falls back to `name` when absent. */
  readonly display_name: string | null;
  /** Server-resolved label (`display_name` or `name`). */
  readonly label: string;
  readonly base_url: string;
  readonly api_key_masked: string;
  readonly headers: Record<string, string>;
  readonly timeout_ms: number | null;
  readonly enabled: boolean;
  /** Keep this profile's idle prompt caches warm with pings (`LLM_HUB_<NAME>_KEEP_WARM`, on by default). */
  readonly keep_warm: boolean;
  readonly models: readonly string[];
  /** Globs over bare model ids that the hub hides and refuses everywhere (`LLM_HUB_<NAME>_EXCLUDE_MODELS`). */
  readonly exclude_models: readonly string[];
  readonly healthy: boolean | null;
  /** True for a managed profile whose local server is stopped on purpose and starts on the next request. */
  readonly idle?: boolean;
  /** True for a native GitHub Copilot profile. */
  readonly copilot: boolean;
  readonly peer: boolean;
  readonly peer_allow_lan: boolean;
  readonly peer_smart_auto: boolean;
}

/** `LLM_HUB_KEEP_WARM` and `LLM_HUB_KEEP_WARM_IDLE_CAP_MINUTES`, as the hub reads them. */
export interface KeepWarmSettings {
  readonly enabled: boolean;
  readonly idle_cap_minutes: number;
  /** The service environment sets one of the variables, so a saved value does not take effect. */
  readonly overridden_by_env: boolean;
}

export interface MediaFallbackSettings {
  readonly enabled: boolean;
  readonly skip: boolean;
  /** The `<profile>/<model>` that captions images; `null` when captions are off. */
  readonly vision_model: string | null;
  /** The `<profile>/<model>` that transcribes audio; `null` when transcripts are off. */
  readonly stt_model: string | null;
  /** The service environment sets one of the variables, so a saved value does not take effect. */
  readonly overridden_by_env: boolean;
}

/** Keep-warm pings and their estimated savings. Pings are counted in cost, not in requests. */
export interface KeepWarmFigures {
  readonly keepwarm_pings: number;
  readonly keepwarm_cost_usd: number;
  /** User requests that came back after an idle gap, read the cache, and had a ping in the gap. */
  readonly idle_returns_cached: number;
  /** Estimated USD saved on those returns; an estimate, not a bill line. */
  readonly est_write_saved_usd: number;
  /** False when the figures are in-memory counters that reset at restart. */
  readonly persisted: boolean;
}

export type UpdateInstallPath = "handover" | "swap";

export interface UpdateChange {
  readonly subject: string;
  readonly sha: string;
  readonly author: string | null;
  readonly url: string;
}

export interface UpdateResult {
  readonly kind: "applied" | "up_to_date" | "available" | "failed" | "skipped";
  readonly message: string;
  readonly at_ms: number;
}

export interface UpdateStatus {
  readonly current_version: string;
  readonly latest_version: string | null;
  readonly up_to_date: boolean | null;
  readonly auto_update: boolean;
  readonly auto_update_overridden_by_env: boolean;
  readonly schedule: string;
  readonly schedule_overridden_by_env: boolean;
  readonly schedule_presets: readonly string[];
  readonly next_check_at: number | null;
  readonly readonly: boolean;
  readonly source_install: boolean;
  readonly checking: boolean;
  readonly last_check_ms: number | null;
  readonly last_result: UpdateResult | null;
  readonly last_install_path: UpdateInstallPath | null;
  readonly changes: readonly UpdateChange[];
  readonly changes_truncated: number;
  readonly compare_url: string;
}

export interface HubMeta {
  readonly profiles: readonly ProfileRow[];
  /** Default fallback chain of model ids, tried in order on failure. */
  readonly default_fallbacks: readonly string[];
  readonly readonly: boolean;
  /** `LLM_HUB_COPILOT_PRICES_REFRESH_SECS`; 0 means the fetch is off. */
  readonly copilot_prices_refresh_secs: number;
  readonly keep_warm: KeepWarmSettings;
  readonly media_fallback: MediaFallbackSettings;
  readonly persistent: boolean;
  readonly auth_enabled: boolean;
  readonly version: string;
}

export interface StatsEntry {
  readonly key: string;
  readonly requests: number;
  readonly errors: number;
  readonly tokens_in: number;
  readonly tokens_out: number;
  readonly cache_read_tokens: number;
  readonly cache_write_tokens: number;
  readonly p50_ms: number;
  readonly p95_ms: number;
  readonly ttft_p50_ms: number;
  readonly ttft_p95_ms: number;
  readonly tokens_per_sec_p50: number;
  readonly tokens_per_sec_avg: number;
  readonly cost_usd: number;
}

export interface StatsOverview extends KeepWarmFigures {
  readonly requests: number;
  readonly errors: number;
  readonly tokens_in: number;
  readonly tokens_out: number;
  readonly cache_read_tokens: number;
  readonly cache_write_tokens: number;
  readonly cache_hit_rate_pct: number;
  readonly p50_ms: number;
  readonly p95_ms: number;
  readonly ttft_p50_ms: number;
  readonly ttft_p95_ms: number;
  readonly tokens_per_sec_p50: number;
  readonly tokens_per_sec_avg: number;
  readonly cost_usd: number;
}

export interface StatsPricing {
  readonly configured: boolean;
  readonly note: string;
}

/** One Smart Auto tier and role group of `GET /api/stats` `by_tier_role`. */
export interface TierRoleRow {
  readonly tier: string;
  readonly role: string;
  readonly requests: number;
  readonly cost_usd: number;
  readonly completed_attempts: number;
  /** Null when the group has no completed attempt. */
  readonly cost_per_completed_usd: number | null;
  /** Verified outcome code to the number of the group's attempts that carry it. */
  readonly outcomes: Readonly<Record<string, number>>;
}

export interface CacheCauseStats {
  readonly cause: "first" | "model_switch" | "prompt_shrank" | "idle_no_ping" | "idle_over_ttl" | "prefix_changed";
  readonly count: number;
  readonly tokens: number;
  readonly usd: number;
}

export interface CacheTopSession {
  readonly worker: string;
  readonly client: string | null;
  readonly model: string | null;
  readonly big_misses: number;
  readonly miss_usd: number;
  readonly hit_rate_pct: number;
}

export type CacheRange = "1h" | "1d" | "7d" | "30d" | "all";

export interface CacheStats {
  readonly range: CacheRange;
  readonly hit_rate_pct: number;
  readonly requests: number;
  readonly big_misses: number;
  readonly miss_usd: number;
  readonly by_cause: readonly CacheCauseStats[];
  readonly top_sessions: readonly CacheTopSession[];
}

export interface StatsSnapshot {
  readonly range: string;
  readonly persistent: boolean;
  readonly filterable: boolean;
  readonly overview: StatsOverview;
  readonly profiles: readonly StatsEntry[];
  readonly models: readonly StatsEntry[];
  readonly pricing: StatsPricing;
  readonly series_bucket?: string;
  readonly series?: readonly SeriesPoint[];
  readonly by_tier_role: readonly TierRoleRow[];
}

export interface SeriesPoint {
  readonly ts_ms: number;
  readonly key: string;
  readonly requests: number;
  readonly tokens_in: number;
  readonly tokens_out: number;
  readonly cache_read_tokens: number;
  readonly cache_write_tokens: number;
  readonly cost_usd: number;
}

export type StatsRange = "live" | "1d" | "7d" | "30d" | "all";

export interface UsageRow {
  readonly reset_ms?: number | null;
  readonly failure_class?: ErrorClass;
  readonly served_provider?: string | null;
  readonly ts_ms: number;
  readonly model: string;
  readonly profile: string;
  readonly status: number;
  readonly latency_ms: number;
  readonly ttft_ms: number | null;
  readonly tokens_in: number;
  readonly tokens_out: number;
  readonly cache_read_tokens: number;
  readonly cache_write_tokens: number;
  readonly cache_write_source: "reported" | "uncached_input" | "none";
  readonly uncached_input_tokens: number;
  readonly cost_usd: number;
  readonly error?: string | null;
  /** Caller signature: User-Agent plus harness markers. */
  readonly client?: string | null;
}

export interface UsageReport {
  readonly total_requests: number;
  readonly total_errors: number;
  readonly total_tokens_in: number;
  readonly total_tokens_out: number;
  readonly recent: readonly UsageRow[];
}

export interface ErrorEntry extends UsageRow {
  /** Request id for `POST /api/errors/resolve`. Null for the JSON store, which cannot mark rows. */
  readonly id: number | null;
  /** Unix ms when the error was marked solved. Null while open. */
  readonly resolved_ms: number | null;
  readonly class: ErrorClass;
}

export type ErrorClass = "real" | "recovered" | "entitlement" | "quota" | "budget" | "invalid_model" | "unavailable" | "unsupported";

export interface ErrorsReport {
  readonly real_errors: number;
  readonly warning_errors: number;
  readonly quota_errors: number;
  readonly budget_errors: number;
  readonly invalid_model_errors: number;
  readonly unavailable_errors: number;
  readonly unsupported_errors: number;
  readonly range: string;
  /** All failed calls in the window, solved included. */
  readonly total_errors: number;
  /** Failed calls in the window not yet marked solved. */
  readonly open_errors: number;
  /** Failed attempts a fallback absorbed. Not in `open_errors`. */
  readonly recovered_errors: number;
  /** Failures of a key or model without balance or plan. Not in `open_errors`. */
  readonly entitlement_errors: number;
  readonly recent: readonly ErrorEntry[];
  /** Every failure in the window grouped by normalized signature, largest first. */
  readonly groups: readonly ErrorGroup[];
}

export interface NameCount {
  readonly name: string;
  readonly count: number;
}

export interface ErrorGroup {
  readonly reset_ms?: number | null;
  /** Key for `POST /api/errors/resolve-group`. */
  readonly signature: string;
  readonly count: number;
  readonly open: number;
  readonly resolved: number;
  readonly first_ts_ms: number;
  readonly last_ts_ms: number;
  /** Top few by failure count; `profile_count` and `model_count` give the full number. */
  readonly profiles: readonly NameCount[];
  readonly models: readonly NameCount[];
  readonly profile_count: number;
  readonly model_count: number;
  /** Raw reason of the newest failure in the group. */
  readonly sample: string | null;
  readonly sample_status: number;
  readonly class: ErrorClass;
}

export type ErrorsRange = "1d" | "7d" | "30d" | "all";

export type AutoTurn = "routed" | "reused" | "default";

/** The Copilot Auto tier a decision was routed on. */
export type AutoTier = "efficiency" | "balance" | "intelligence" | "fast";

export interface AutoDecision {
  readonly ts_ms: number;
  readonly session: string | null;
  readonly profile: string;
  readonly auto_pick: string;
  readonly model: string;
  readonly swap_reason: string | null;
  readonly complexity: "low" | "medium" | "high" | null;
  readonly selection_reason: string | null;
  readonly turn: AutoTurn;
  readonly estimated_prompt_tokens: number;
  readonly tier: AutoTier;
}

export interface AutoDecisionsResponse {
  readonly decisions: readonly AutoDecision[];
}

export interface ApiKeyRow {
  readonly name: string;
  readonly masked: string;
  readonly enabled: boolean;
  readonly created_ms: number;
}

export interface KeysResponse {
  readonly persistent: boolean;
  readonly keys: readonly ApiKeyRow[];
}

export interface AliasRow {
  readonly name: string;
  readonly target: string;
  readonly created_ms: number;
  readonly updated_ms: number;
}

export interface AliasesResponse {
  readonly persistent: boolean;
  readonly aliases: readonly AliasRow[];
}

export type ExtensionKind = "builtin" | "rules" | "library" | "hook";

export type ExtensionDisabledBy = "env" | "ui" | null;

export interface ExtensionRuleStatus {
  readonly name: string;
  readonly phase: string;
  readonly mode: "enforce" | "shadow";
  readonly enabled: boolean;
  readonly disabled_by: ExtensionDisabledBy;
}

export interface ExtensionStatus {
  readonly name: string;
  readonly kind: ExtensionKind;
  readonly phases: readonly string[];
  readonly enabled: boolean;
  readonly disabled_by: ExtensionDisabledBy;
  readonly rules?: readonly ExtensionRuleStatus[];
}

export interface ExtensionsResponse {
  readonly extensions: readonly ExtensionStatus[];
}

export type ModelHealth = "healthy" | "degraded" | "failing" | "insufficient_data";

export type InsightsRange = "1d" | "7d" | "30d" | "all";

export interface HarnessInsight {
  readonly harness: string;
  readonly requests: number;
  readonly success_rate_pct: number;
  readonly ttft_p50_ms: number | null;
  readonly decode_tokens_per_sec_p50: number | null;
}

export interface UseCasePick {
  readonly use_case: string;
  readonly model: string;
  readonly ranked: boolean;
  readonly reason: string;
  readonly candidates: readonly string[];
  /** Up to three models for this use case, best first. */
  readonly top: readonly string[];
}

export interface ModelInsight {
  readonly model: string;
  readonly profile: string;
  readonly context_window: number | null;
  readonly use_cases: readonly string[];
  readonly summary: string | null;
  readonly requests: number;
  readonly errors: number;
  readonly success_rate_pct: number;
  readonly consecutive_failures: number;
  readonly health: ModelHealth;
  readonly ttft_p50_ms: number | null;
  readonly ttft_p95_ms: number | null;
  readonly latency_p50_ms: number | null;
  readonly decode_tokens_per_sec_p50: number | null;
  readonly prefill_tokens_per_sec_p50: number | null;
  readonly cache_hit_rate_pct: number;
  readonly tokens_in: number;
  readonly tokens_out: number;
  readonly top_errors: ReadonlyArray<{ readonly reason: string; readonly count: number }>;
  readonly last_success_ms: number | null;
  readonly last_error_ms: number | null;
  readonly ranked: boolean;
  readonly quality_score: number | null;
  readonly stability_score: number | null;
  readonly speed_score: number | null;
  readonly overall_score: number | null;
  /** Estimated spend in the window; null when the model had no priced calls. */
  readonly cost_usd: number | null;
  /** Spend per successful call, in US cents. */
  readonly cost_per_call_cents: number | null;
  /** Runs on a local profile, so it costs nothing. */
  readonly free: boolean;
  /** Overall score per US cent per successful call. */
  readonly value_score: number | null;
  /** Smart Auto attempts this model solved that got a tests, review or user outcome. */
  readonly verified_outcomes: number;
  readonly verified_passed: number;
  readonly verified_pass_pct: number | null;
  /** Verified sessions this model led, and how many it solved. */
  readonly sessions_verified: number;
  readonly sessions_solved: number;
  readonly by_harness: readonly HarnessInsight[];
  readonly best_harness: string | null;
}

export interface InsightLeaders {
  readonly best_overall: readonly string[];
  readonly most_stable: readonly string[];
  readonly best_verified: readonly string[];
  readonly fastest_first_token: readonly string[];
  readonly fastest_decode: readonly string[];
  readonly fastest_prefill: readonly string[];
  readonly most_used: readonly string[];
}

export interface InsightsReport {
  readonly range: string;
  readonly min_requests: number;
  readonly generated_ms: number;
  readonly leaders: InsightLeaders;
  readonly best_for: readonly UseCasePick[];
  readonly best_free: readonly string[];
  readonly best_value: readonly string[];
  readonly sessions: SessionsInsight;
  readonly harnesses: readonly HarnessInsight[];
  readonly models: readonly ModelInsight[];
}

export interface SessionsInsight {
  readonly total: number;
  readonly verified: number;
  readonly solved: number;
  readonly solved_pct: number | null;
  readonly best_models: readonly string[];
}

export interface ModelPick {
  readonly by: string;
  readonly model: string;
  readonly value: number;
  readonly reason: string;
  readonly alternatives: ReadonlyArray<{ readonly model: string; readonly value: number }>;
}

export interface CopilotQuota {
  readonly id: string;
  /** `aic` is AI credits (100 AIC = $1). `usd` is a spend budget. */
  readonly unit: "aic" | "requests" | "tokens" | "usd";
  readonly used: number;
  readonly entitlement: number;
  readonly remaining?: number;
  readonly remainingPercentage: number;
  readonly overagePermitted?: boolean;
  readonly resetDate?: string;
  readonly usedUsd?: number;
  readonly limitUsd?: number;
}

export interface QuotaDailyDelta {
  /** UTC day as `YYYY-MM-DD`. */
  readonly day: string;
  readonly profile: string;
  readonly quota: string;
  readonly used_delta: number;
  readonly used_usd_delta: number | null;
}

export interface QuotaHistory {
  readonly range: string;
  readonly daily: readonly QuotaDailyDelta[];
}

export interface CopilotUsageReport {
  readonly profile: string;
  /** `copilot` or `bifrost`. */
  readonly kind?: string;
  readonly source: string;
  readonly updatedAt: number;
  readonly fetchedAt: string;
  readonly quotas: readonly CopilotQuota[];
}

/** A profile with a quota source, from `GET /api/usage/sources`. */
export interface UsageSource {
  readonly profile: string;
  readonly label: string;
  readonly kind: string;
}

export interface UsageSourcesReport {
  readonly sources: readonly UsageSource[];
}

/** Where one Smart Auto dispatch stands; a dispatch emits selected, started, then one terminal state. */
export type SelectionState = "selected" | "started" | "completed" | "rejected" | "cancelled";

type SelectionStage = "solver" | "judge" | "critic" | "repair";

type SelectionRole = "planning" | "investigation" | "implementation" | "validation" | "conversation";

type SelectionEffort = "none" | "minimal" | "low" | "medium" | "high" | "xhigh" | "max";

/** The score parts of one Smart Auto pick. */
export interface SelectionScore {
  readonly quality: number;
  readonly cost: number;
  readonly speed: number;
  readonly penalty: number;
  readonly capable: boolean;
  readonly total: number;
}

/** Why the router chose a model: codes and numbers only. */
export interface SelectionWhy {
  readonly role_reason: string | null;
  readonly directive: "applied" | "cleared" | "no_match" | null;
  readonly score: SelectionScore | null;
  readonly runners_up: readonly { readonly model: string; readonly score: number }[];
}

/** One row of `GET /api/smart-auto/history`. Scope keys are salted hashes; no prompt or response text is present. */
export interface SelectionEvent {
  readonly seq: number;
  readonly ts_ms: number;
  readonly workflow: string | null;
  readonly worker: string | null;
  readonly attempt: string | null;
  readonly turn: string | null;
  readonly selector: string | null;
  readonly tier: string | null;
  readonly role: SelectionRole | null;
  /** The turn's text references a plan, tasks file or skill. `null` on events recorded before this field. */
  readonly plan_backed?: boolean | null;
  readonly stage: SelectionStage;
  readonly model: string;
  readonly state: SelectionState;
  readonly reason: string | null;
  /** Why the router chose the model. Absent on events before policy version 2 and on non-solver events. */
  readonly why?: SelectionWhy | null;
  readonly policy_version: number;
  readonly requested_effort: SelectionEffort | null;
  readonly selected_effort: SelectionEffort | null;
  readonly sent_effort: SelectionEffort | null;
  readonly confirmed_effort: SelectionEffort | null;
  readonly status: number | null;
  readonly latency_ms: number | null;
  readonly tokens_in: number | null;
  readonly tokens_out: number | null;
  readonly cache_read_tokens: number | null;
  readonly cache_write_tokens: number | null;
}

export interface SelectionHistoryResponse {
  readonly events: readonly SelectionEvent[];
}

/** The stored prompt and answer text of one dispatch attempt. Both are `null` when none was kept. */
export interface SmartAutoAttemptText {
  readonly attempt: string;
  readonly prompt: string | null;
  readonly answer: string | null;
}

/** The `selection` of `GET /api/smart-auto/current`: the worker's main solver event, its active stages and freshness. */
export interface CurrentSelection {
  readonly main: SelectionEvent | null;
  readonly active: readonly SelectionEvent[];
  readonly state: SelectionState;
  readonly age_ms: number;
  readonly stale: boolean;
}

/** `GET /api/smart-auto/current?session=<id>` (or `worker=<id>`); `selection` is null until the worker has one. */
export interface CurrentSelectionResponse {
  readonly selection: CurrentSelection | null;
}

/** Include and exclude globs over "profile/model" ids; "*" matches any run of characters, including "/". */
export interface SmartAutoGlobs {
  readonly include: readonly string[];
  readonly exclude: readonly string[];
}

/** The Smart Auto rules document, from `GET` and `PUT /api/smart-auto/rules`. */
export interface SmartAutoRules extends SmartAutoGlobs {
  /** Global globs that let a model in even when an exclude or include list would keep it out. */
  readonly allow: readonly string[];
  readonly profiles: Readonly<Record<string, SmartAutoGlobs>>;
  /** True keeps each profile's `MODELS` and `EXCLUDE_MODELS` filters in the Smart Auto pool. */
  readonly use_profile_filters: boolean;
  /** Custom roles, and changes to built-in roles. */
  readonly roles: readonly SmartAutoRole[];
}

/** The built-in work roles that a rules role scores as. */
export type SmartAutoBaseRole = "planning" | "investigation" | "implementation" | "validation" | "conversation";

/** One rules role. A name equal to a built-in role changes that role. */
export interface SmartAutoRole extends SmartAutoGlobs {
  readonly name: string;
  readonly base: SmartAutoBaseRole;
  /** Unset follows the top-level `use_profile_filters`. */
  readonly use_profile_filters?: boolean | undefined;
  readonly cues: readonly string[];
  readonly allow: readonly string[];
}

export type SmartAutoRulesSource = "file" | "env" | "none";

/** `GET /api/smart-auto/rules`; `readonly` is true when LLM_HUB_SMART_AUTO_RULES controls the rules. */
export interface SmartAutoRulesResponse {
  readonly source: SmartAutoRulesSource;
  readonly readonly: boolean;
  readonly rules: SmartAutoRules;
}

/** Why the saved rules let a model in (`eligible`) or keep it out. */
export type SmartAutoEffectReason =
  | "eligible"
  | "allowed_override"
  | "excluded_by_global"
  | "excluded_by_profile"
  | "not_in_global_include"
  | "not_in_profile_include"
  | "not_chat"
  | "auto_alias"
  | "hub_namespace";

/** One model from `GET /api/smart-auto/rules/effect`; `matched` is the glob that decided it, if any. */
export interface SmartAutoEffectRow {
  readonly qualified_id: string;
  readonly eligible: boolean;
  readonly reason: SmartAutoEffectReason;
  readonly matched: string | null;
}

export interface SmartAutoEffectResponse {
  readonly rows: readonly SmartAutoEffectRow[];
}

/** What Smart Auto measured about one model on one route (`GET /api/smart-auto/health`). */
export interface ModelHealthRow {
  readonly model: string;
  readonly endpoint: string;
  /** Failures in a row; 0 after an answer. */
  readonly failures: number;
  readonly last_failure: "timeout" | "transport" | "broken_reply" | { readonly status: number } | null;
  /** Milliseconds left before Smart Auto picks the model again; 0 when it is not cooled. */
  readonly cooled_for_ms: number;
  /** Unix milliseconds when the cooldown ends; null when it is not cooled. */
  readonly cooled_until_ms: number | null;
  /** Why the model is cooled when an upstream named the wait, such as a rate limit reset. */
  readonly cooled_reason: string | null;
  /** Share of recent attempts that failed on the model's side, 0 to 1. */
  readonly error_rate: number;
  readonly outcomes: number;
  readonly ttft_ms: number | null;
  readonly samples: number;
  /** 0 (slow) to 10 (fast); null until enough samples. */
  readonly speed: number | null;
}

/** A profile Smart Auto skips as a whole, such as one out of credits. */
export interface ProfileCooldownRow {
  readonly profile: string;
  readonly cooled_for_ms: number;
  readonly cooled_until_ms: number;
  readonly reason: string;
}

export interface ModelHealthSnapshot {
  readonly models: readonly ModelHealthRow[];
  readonly profiles: readonly ProfileCooldownRow[];
  /** Cost score per priced model: 0 dearest, 10 free. */
  readonly costs: Record<string, number>;
}

export type NotificationKind = "proposal" | "guard" | "advisory" | "custom";
export type NotificationSeverity = "info" | "warning" | "critical";
export type NotificationStatus = "pending" | "approved" | "dismissed" | "applied" | "failed";
export type NotificationAction = "approve" | "dismiss";

/** The flag change a tuner proposal applies; `remove` is informational. */
export interface NotificationDiff {
  readonly add: readonly string[];
  readonly remove: readonly string[];
  readonly ctx: number | null;
  readonly old_ctx: number | null;
}

/** One inbox entry from `GET /api/notifications`. */
export interface HubNotification {
  readonly id: string;
  readonly kind: NotificationKind;
  readonly source: string;
  readonly severity: NotificationSeverity;
  readonly title: string;
  readonly body: string;
  readonly profile: string | null;
  readonly model: string | null;
  readonly rule: string | null;
  readonly diff: NotificationDiff | null;
  readonly actions: readonly NotificationAction[];
  readonly status: NotificationStatus;
  readonly created_ms: number;
  readonly updated_ms: number;
  /** Output tail of an approved proposal's apply command. */
  readonly result: string | null;
  /** True when a mute rule with scope `all` matched. */
  readonly muted: boolean;
}

export interface NotificationsResponse {
  readonly notifications: readonly HubNotification[];
  readonly pending: number;
}

/** Glob per field; a rule matches when every field it sets matches. */
export interface NotificationMatcher {
  readonly source?: string | null;
  readonly kind?: string | null;
  readonly rule?: string | null;
  readonly profile?: string | null;
  readonly model?: string | null;
  readonly title?: string | null;
}

export type NotificationMuteScope = "all" | "sinks";

export interface NotificationMute {
  readonly id: string;
  readonly matcher: NotificationMatcher;
  /** Unix ms when the snooze ends; null mutes forever. */
  readonly until_ms: number | null;
  readonly scope: NotificationMuteScope;
  readonly note: string | null;
  readonly origin: "env" | "ui";
  readonly created_ms: number;
}

export interface NotificationMutesResponse {
  readonly mutes: readonly NotificationMute[];
}

export interface DesktopFixStep {
  readonly id: string;
  readonly text: string;
  readonly command: string | null;
  /** True when `POST /api/notifications/desktop/fix/{id}` may run it. */
  readonly runnable: boolean;
}

export interface DesktopStatus {
  readonly enabled: boolean;
  readonly os: "macos" | "linux" | "windows" | "other";
  readonly tool_found: boolean | null;
  readonly session_ok: boolean | null;
  readonly last_ok_ms: number | null;
  readonly last_error: string | null;
  readonly confirmed: boolean;
  readonly steps: readonly DesktopFixStep[];
}

/** `GET /api/local/hardware`. Null fields could not be detected. */
export interface LocalHardware {
  readonly ram_gb: number;
  readonly vram_gb: number;
  readonly unified: boolean;
  readonly cpus: number;
  readonly cpu_name: string | null;
  readonly gpu_name: string | null;
  readonly disk_free_gb: number | null;
  readonly disk_path: string | null;
  readonly mlx_supported: boolean;
  readonly local_profiles: readonly string[];
}

export type LocalPlacement = "gpu" | "split" | "cpu";

export type LocalSpeedClass = "fast" | "usable" | "slow" | "too_slow";

export interface LocalRecommendation {
  readonly key: string;
  readonly quant: string;
  readonly params_b: number;
  readonly size_gb: number;
  /** LMArena coding score, 0 to 10. */
  readonly agent_quality: number | null;
  readonly chat_quality: number | null;
  readonly good_for: string;
  readonly placement: LocalPlacement;
  readonly tokens_per_second: number;
  readonly speed: LocalSpeedClass;
}

export interface LocalRecommendResponse {
  readonly coding_agent: readonly LocalRecommendation[];
  /** Why no model qualifies as a coding agent. */
  readonly coding_agent_note: string | null;
  /** Chat and simple tasks. */
  readonly models: readonly LocalRecommendation[];
}

/** `GET /api/local/hf/search`. */
export interface HfSearchResponse {
  readonly repos: readonly HfRepo[];
}

export interface HfRepo {
  readonly repo: string;
  readonly downloads: number | null;
  readonly likes: number | null;
  /** Hugging Face sends `false`, or the gate kind as text. */
  readonly gated: boolean | string | null;
}

/** `GET /api/local/hf/files`. A split model is one entry, named after its first shard. */
export interface HfFilesResponse {
  readonly commit: string;
  readonly files: readonly HfFile[];
}

export interface HfFile {
  readonly name: string;
  readonly size_bytes: number | null;
  readonly quant: string | null;
  readonly shards: number | null;
}

export type DownloadState = "running" | "paused" | "done" | "failed";

export interface DownloadJob {
  readonly id: string;
  readonly format: string;
  readonly state: DownloadState;
  readonly done_bytes: number;
  readonly total_bytes: number | null;
  readonly error: string | null;
}

export interface DownloadsResponse {
  readonly jobs: readonly DownloadJob[];
}

export interface DownloadRequest {
  readonly format: "gguf";
  readonly profile: string;
  readonly repo: string;
  readonly file: string;
  readonly id: string;
  readonly ctx?: number;
}
