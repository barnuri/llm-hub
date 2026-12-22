use std::time::Duration;

pub const MODELS_FANOUT_TIMEOUT: Duration = Duration::from_secs(5);
pub const MODELS_CACHE_TTL: Duration = Duration::from_mins(1);
/// How long a handover successor waits for its first model fan-out before it listens. It stays
/// well under the minute the old process waits for the successor to listen.
pub const SUCCESSOR_WARM_UP_LIMIT: Duration = Duration::from_secs(15);
pub const DEFAULT_MAX_REPLAY_BYTES: usize = 256 * 1024 * 1024;
/// Largest request body the proxy accepts, judged by `Content-Length` before it is buffered.
pub const DEFAULT_MAX_REQUEST_BODY_BYTES: usize = 32 * 1024 * 1024;
/// The `OpenAI` audio upload limit: multipart bodies are buffered up to this so
/// their `model` field can be rewritten per attempt.
pub const MAX_MULTIPART_BYTES: usize = 25 * 1024 * 1024;
pub const POOL_MAX_IDLE_PER_HOST: usize = 100;
pub const POOL_IDLE_TIMEOUT: Duration = Duration::from_secs(90);
pub const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
/// TCP keepalive on upstream connections, so a dead pooled connection is found before reuse.
pub const TCP_KEEPALIVE: Duration = Duration::from_secs(30);
/// The wait before an upstream request that failed before it reached the server is sent again.
pub const SEND_RETRY_DELAY: Duration = Duration::from_millis(250);
pub const LIVE_FEED_CAPACITY: usize = 256;
pub const LIVE_KEEP_ALIVE_INTERVAL: Duration = Duration::from_secs(15);
pub const LIVE_KEEP_ALIVE_TEXT: &str = "keep-alive";
pub const DEFAULT_PORT: u16 = 8410;
pub const DEFAULT_BIND: &str = "127.0.0.1";
pub const ENV_FILE: &str = ".env";
/// Hub log directory, relative to the working directory; managed processes log here too.
pub const LOGS_DIR: &str = "logs";
pub const DEFAULT_MANAGED_IDLE_SECS: u64 = 900;
pub const DEFAULT_MANAGED_START_TIMEOUT_SECS: u64 = 120;
pub const MANAGED_READY_POLL_INTERVAL: Duration = Duration::from_millis(200);
pub const MANAGED_IDLE_CHECK_INTERVAL: Duration = Duration::from_secs(1);
/// How long a managed process gets to exit after SIGTERM before it is killed.
#[cfg(not(test))]
pub const MANAGED_STOP_GRACE: Duration = Duration::from_secs(5);
/// Unit tests wait for this to kill a child that ignores SIGTERM, so it is short there (the integration tests run the real binary).
#[cfg(test)]
pub const MANAGED_STOP_GRACE: Duration = Duration::from_millis(500);
/// `LLM_HUB_<P>_KIND` value of a profile whose registry models the hub serves itself.
pub const LOCAL_PROFILE_KIND: &str = "local";
/// Base URL a `KIND=local` profile gets when it sets none, so it counts as a local profile.
pub const LOCAL_PROFILE_BASE_URL: &str = "http://127.0.0.1";
pub const DEFAULT_LOCAL_IDLE_SECS: u64 = 1800;
pub const DEFAULT_LOCAL_START_TIMEOUT_SECS: u64 = 600;
pub const DEFAULT_LOCAL_STREAM_IDLE_SECS: u64 = 600;
pub const TUNER_AUTO_APPROVE_DEFAULT_RULES: [&str; 1] = ["cache_reuse_unsupported"];
pub const DEFAULT_LOCAL_LLAMA_BIN: &str = "~/.local/bin/llama";
/// Program name the hub resolves on PATH when `DEFAULT_LOCAL_LLAMA_BIN` is not executable.
pub const LOCAL_LLAMA_BIN_ON_PATH: &str = "llama";
/// Program name of the external mistral.rs server the hub resolves on PATH.
pub const LOCAL_MISTRALRS_BIN_ON_PATH: &str = "mistralrs";
pub const DEFAULT_LOCAL_MODELS_DIR: &str = "~/models";
pub const DEFAULT_LOCAL_HF_CACHE: &str = "~/.cache/huggingface/hub";
/// JSONL file of mistral.rs gate records (one JSON object per line) that `LOCAL_GATE_FILE` reads.
pub const DEFAULT_LOCAL_GATE_FILE: &str = "~/.config/llama/mistralrs-gates.jsonl";
pub const STATS_MAX_MODEL_KEYS: usize = 1000;
pub const STATS_OVERFLOW_KEY: &str = "other";
/// Rolling tail kept per response for scraping the `usage` object.
pub const USAGE_SCRAPE_TAIL_BYTES: usize = 64 * 1024;

/// Failed requests are stored with at most this much of the upstream reason.
pub const ERROR_REASON_MAX_CHARS: usize = 500;

/// Statuses at or above this are failures in stats, the store, and the log.
pub const ERROR_STATUS_MIN: u16 = 400;

/// A model needs this many calls in the window before insights rank it.
pub const DEFAULT_INSIGHTS_MIN_REQUESTS: u64 = 5;

/// Window `/api/insights` uses when `range` is omitted.
pub const DEFAULT_INSIGHTS_RANGE: &str = "7d";

/// How long an SSE response may produce no upstream bytes before the hub sends
/// a keepalive comment. A slow local model answers the request headers in
/// milliseconds and then goes silent for the whole prefill (measured: 113s on a
/// ~30k-token prompt), which idle-timeout logic downstream cannot tell apart
/// from a dead connection. 15s sits well inside the usual 30s/60s idle limits.
pub const DEFAULT_SSE_KEEPALIVE_MS: u64 = 15_000;
/// How long a Smart Auto streamed attempt on a remote profile may wait for its first byte
/// before the hub marks the model and tries the next one.
pub const DEFAULT_FIRST_BYTE_TIMEOUT_MS: u64 = 20_000;
/// Prompt size from which the Smart Auto first-byte limit grows.
pub const FIRST_BYTE_SCALE_FROM_TOKENS: u64 = 50_000;
/// Prompt tokens per extra second of the Smart Auto first-byte limit.
pub const FIRST_BYTE_TOKENS_PER_SECOND: u64 = 10_000;
/// How long the hub skips a profile whose upstream says it is out of credits.
pub const DEFAULT_QUOTA_COOLDOWN_SECS: u64 = 86_400;
/// The keepalive itself. A line starting with `:` is a comment in the SSE
/// grammar, so every conformant parser drops it before it reaches the message
/// stream — it is inert in both the `OpenAI` and Anthropic dialects.
pub const SSE_KEEPALIVE_FRAME: &str = ": llm-hub keepalive\n\n";

/// Forwarded on native `/v1/messages` attempts only.
pub const HEADER_ANTHROPIC_BETA: &str = "anthropic-beta";
pub const HEADER_FALLBACKS: &str = "x-llm-hub-fallbacks";
pub const HEADER_FALLBACKS_ALIAS: &str = "x-fallbacks";
pub const HEADER_TIMEOUT_MS: &str = "x-llm-hub-timeout-ms";
/// One time limit for the whole fallback chain, in milliseconds from the hub receiving the request.
pub const HEADER_DEADLINE_MS: &str = "x-llm-hub-deadline-ms";
pub const HEADER_RETRY_ON: &str = "x-llm-hub-retry-on";
pub const HEADER_SERVED_MODEL: &str = "x-llm-hub-model";
pub const HEADER_ATTEMPTS: &str = "x-llm-hub-attempts";
pub const HEADER_SYSTEM_PROMPT_MODE: &str = "x-llm-hub-system-prompt-mode";
pub const HEADER_REASONING_STRIP: &str = "x-llm-hub-reasoning-strip";
/// Response-side diagnostic: which request transforms actually fired.
pub const HEADER_TRANSFORMS: &str = "x-llm-hub-transforms";
/// Harnesses without a native session header (opencode) name their conversation in this one.
pub const HEADER_SESSION_ID: &str = "x-llm-hub-session-id";
/// Response-side diagnostic on `<profile>/auto`: Auto's own pick, as a qualified id.
pub const HEADER_AUTO_PICK: &str = "x-llm-hub-auto-pick";
/// Response-side diagnostic on `<profile>/auto`: why the served model was chosen.
pub const HEADER_AUTO_REASON: &str = "x-llm-hub-auto-reason";
/// Cap for `x-llm-hub-auto-reason`, in characters; the value is ASCII only.
pub const AUTO_REASON_HEADER_MAX_CHARS: usize = 200;
/// `GET /api/copilot/auto/decisions` returns this many decisions without `limit`.
pub const AUTO_DECISIONS_DEFAULT_LIMIT: usize = 50;
/// The most decisions one `GET /api/copilot/auto/decisions` returns.
pub const AUTO_DECISIONS_MAX_LIMIT: usize = 200;
/// `GET /api/smart-auto/history` returns this many events without `limit`.
pub const SELECTION_HISTORY_DEFAULT_LIMIT: usize = 200;
/// The most events one `GET /api/smart-auto/history` returns.
pub const SELECTION_HISTORY_MAX_LIMIT: usize = 1000;

/// Cap for `x-llm-hub-system-prompt-mode: truncate`, in CHARACTERS (not bytes
/// — see the UTF-8 note in transforms.rs).
pub const SYSTEM_PROMPT_MAX_CHARS: usize = 1000;

/// `OpenAI` and Bedrock Converse both reject function names over 64 bytes, so
/// this one is a BYTE limit — unlike `SYSTEM_PROMPT_MAX_CHARS`, it is what the
/// provider actually enforces.
pub const MAX_TOOL_NAME_LEN: usize = 64;
/// Hex characters of the name digest appended to a truncated tool name.
pub const TOOL_NAME_HASH_LEN: usize = 8;
/// `MAX_TOOL_NAME_LEN` - `TOOL_NAME_HASH_LEN` - 1 (the `_` separator).
pub const TOOL_NAME_PREFIX_LEN: usize = MAX_TOOL_NAME_LEN - TOOL_NAME_HASH_LEN - 1;

/// Every Anthropic Messages request lands on the upstream's chat-completions
/// endpoint regardless of the client-facing path.
pub const ANTHROPIC_UPSTREAM_PATH: &str = "/v1/chat/completions";
pub const ANTHROPIC_MESSAGE_ID_PREFIX: &str = "msg_";
/// Signature attached to every `thinking` block translated from upstream
/// reasoning. Claude Code silently drops a thinking block that has no
/// signature, and there is no real signing key locally, so this only satisfies
/// the shape. It is never forwarded upstream.
pub const ANTHROPIC_THINKING_SIGNATURE: &str = "llm-hub-unsigned";
/// Ceiling for a transform that must buffer a whole (non-SSE) body.
pub const MAX_TRANSFORM_BUFFER_BYTES: usize = 8 * 1024 * 1024;

/// Requests a worker needs in the active window to keep an idle stream pinging.
pub const KEEP_WARM_ACTIVE_WORKER_REQUESTS: usize = 100;
/// Window in which worker requests count toward the keep-warm exemption.
pub const KEEP_WARM_ACTIVE_WORKER_WINDOW: Duration = Duration::from_hours(2);

/// How often the running process re-reads `.env` for external edits.
pub const ENV_WATCH_INTERVAL: Duration = Duration::from_secs(1);
/// launchd `LaunchAgent` label (and plist file stem) on macOS.
pub const SERVICE_LABEL: &str = "com.barnuri.llm-hub";
/// Port baked into the service definitions as `LLM_HUB_PORT` — process env
/// wins over `.env`, so installed services always serve here.
pub const SERVICE_PORT: u16 = 8888;
/// Bind address baked into the service definitions as `LLM_HUB_BIND`.
pub const SERVICE_BIND: &str = "0.0.0.0";
/// systemd user unit name on Linux / Task Scheduler task name on Windows.
#[cfg_attr(
    not(any(target_os = "linux", windows)),
    allow(
        dead_code,
        reason = "Only the Linux and Windows service managers use it"
    )
)]
pub const SERVICE_NAME: &str = "llm-hub";
pub const GITHUB_REPO: &str = "barnuri/llm-hub";
pub const VERSION: &str = env!("LLM_HUB_VERSION");
/// Commit this binary was built from: `GIT_SHA` at build time, else `git rev-parse HEAD`, else `unknown`.
pub const GIT_SHA: &str = env!("LLM_HUB_GIT_SHA");
/// Unix milliseconds when `build.rs` last ran.
pub const BUILT_AT_MS: &str = env!("LLM_HUB_BUILT_AT_MS");

/// Claude Code's `[1m]` suffix / native long-context window size.
pub const CONTEXT_TOKENS_1M: u64 = 1_000_000;
/// The window a bare id of a 1M model lists: the 200k a client gets without `[1m]`.
pub const CONTEXT_TOKENS_200K: u64 = 200_000;
/// The smallest upstream window that gets a `[1m]` id. GPT models list about 922k (a 1.05M
/// window minus 128k output), so the long-context class starts below 1M.
pub const LONG_CONTEXT_MIN_TOKENS: u64 = 800_000;
/// Suffix Claude Code appends to treat a gateway model id as 1M context.
pub const CONTEXT_1M_SUFFIX: &str = "[1m]";
/// Claude Code sends a `[1m]` model as the bare id plus this `anthropic-beta`, `context-1m-<date>`.
pub const CONTEXT_1M_BETA_PREFIX: &str = "context-1m-";

/// The hub refuses a request locally only when its byte-based prompt estimate exceeds the known
/// limit by this percentage. One token per four bytes overstates real agent bodies (JSON framing,
/// escaping, tool schemas) by about 1.46x: a session Claude Code measured at 0.75M tokens
/// estimated at 1.09M and was refused against a 1M limit. Requests inside the margin go to the
/// upstream, whose real 400 teaches the limit.
pub const PROMPT_REFUSAL_MARGIN_PERCENT: u64 = 150;

/// `LLM_HUB_<NAME>_AUTH` value for the direct GitHub OAuth bearer flow.
pub const COPILOT_AUTH_OPENCODE: &str = "github-copilot";
/// `LLM_HUB_<NAME>_AUTH` value for the VS Code Copilot token-exchange flow.
pub const COPILOT_AUTH_VSCODE: &str = "github-copilot-vscode";
/// Public OAuth App client id opencode uses for Copilot device login.
pub const COPILOT_OPENCODE_CLIENT_ID: &str = "Ov23li8tweQw6odWQebz";
/// Public GitHub App client id of the VS Code Copilot extension.
pub const COPILOT_VSCODE_CLIENT_ID: &str = "Iv1.b507a08c87ecfe98";
pub const GITHUB_OAUTH_SCOPE: &str = "read:user";
pub const DEFAULT_GITHUB_DOMAIN: &str = "github.com";
pub const DEFAULT_GITHUB_API_URL: &str = "https://api.github.com";
pub const DEFAULT_GH_PATH: &str = "gh";
/// OS credential store service name for GitHub tokens from `copilot login`.
pub const CREDENTIAL_SERVICE: &str = "llm-hub";
pub const COPILOT_EDITOR_VERSION: &str = "vscode/1.107.0";
pub const COPILOT_EDITOR_PLUGIN_VERSION: &str = "copilot-chat/0.35.0";
pub const COPILOT_VSCODE_USER_AGENT: &str = "GitHubCopilotChat/0.35.0";
pub const COPILOT_VSCODE_API_VERSION: &str = "2025-04-01";
pub const COPILOT_INTEGRATION_ID: &str = "vscode-chat";
pub const COPILOT_OPENAI_INTENT: &str = "conversation-edits";
/// A Copilot token is refreshed this long before its `expires_at`.
pub const COPILOT_TOKEN_REFRESH_MARGIN: Duration = Duration::from_mins(5);
/// How long a successful `copilot_internal/user` lookup is reused.
pub const COPILOT_USER_TTL: Duration = Duration::from_hours(1);
/// How long a failed `copilot_internal/user` lookup waits before it is retried.
pub const COPILOT_USER_RETRY: Duration = Duration::from_mins(1);
/// How long a Copilot quota snapshot is served before a refresh. The quota API
/// lags GitHub's billing, so polling faster gains nothing.
pub const COPILOT_USAGE_TTL: Duration = Duration::from_mins(1);
/// GitHub's "Models and pricing for GitHub Copilot" page, served as Markdown.
pub const COPILOT_PRICES_URL: &str = "https://docs.github.com/api/article/body?pathname=/en/copilot/reference/copilot-billing/models-and-pricing";
/// GitHub's "AI model comparison" page, served as Markdown. Its task table describes each model.
pub const COPILOT_DESCRIPTIONS_URL: &str = "https://docs.github.com/api/article/body?pathname=/en/copilot/reference/ai-models/model-comparison";
/// Default for `LLM_HUB_COPILOT_PRICES_REFRESH_SECS`: fetch the Copilot price table daily.
pub const DEFAULT_COPILOT_PRICES_REFRESH_SECS: u64 = 86_400;
/// The shortest time between two fetches, so an unpriced model cannot cause a fetch loop.
pub const COPILOT_PRICES_MIN_GAP: Duration = Duration::from_hours(1);
/// Suffix of a model id advertised with a one-million-token window.
pub const LONG_CONTEXT_SUFFIX: &str = "[1m]";
pub const COPILOT_PRICES_TIMEOUT: Duration = Duration::from_secs(20);
/// Added to the device-flow poll `interval` so polls never arrive early.
pub const COPILOT_DEVICE_POLL_MARGIN: Duration = Duration::from_secs(1);
pub const GH_TOKEN_TIMEOUT: Duration = Duration::from_secs(10);

/// Default for `LLM_HUB_KEEP_WARM`: keep an idle Copilot Claude prompt cache warm.
pub const DEFAULT_KEEP_WARM_ENABLED: bool = true;
/// Default for `LLM_HUB_KEEP_WARM_IDLE_CAP_MINUTES`: stop pinging a stream this long after its last user request.
pub const DEFAULT_KEEP_WARM_IDLE_CAP_MINUTES: u64 = 30;
/// The shortest idle cap an operator can set.
pub const KEEP_WARM_MIN_IDLE_CAP_MINUTES: u64 = 5;
/// The longest idle cap an operator can set: one week.
pub const KEEP_WARM_MAX_IDLE_CAP_MINUTES: u64 = 7 * 24 * 60;
/// A stream is pinged once it has been quiet this long. The Copilot prompt cache lasts about five minutes.
pub const KEEP_WARM_PING_INTERVAL: Duration = Duration::from_mins(4);
/// The Copilot prompt cache lifetime after its last use, in milliseconds.
pub const PROMPT_CACHE_TTL_MS: u64 = 300_000;
/// How often the keep-warm loop looks for due streams.
pub const KEEP_WARM_TICK: Duration = Duration::from_secs(15);
/// At most this many keep-warm pings start in any one minute, across all streams.
pub const KEEP_WARM_PINGS_PER_MINUTE: u32 = 10;
/// Streams kept at once. The least recently used stream is dropped first.
pub const KEEP_WARM_MAX_STREAMS: usize = 16;
/// A stream whose request body is larger than this is not kept.
pub const KEEP_WARM_MAX_BODY_BYTES: usize = 8 * 1024 * 1024;
/// Request bodies kept across all streams.
pub const KEEP_WARM_MAX_TOTAL_BYTES: usize = 64 * 1024 * 1024;
/// A response must have cached at least this many prompt tokens for its stream to be kept.
pub const KEEP_WARM_MIN_CACHED_TOKENS: u64 = 2_048;
/// The `client` signature that keep-warm pings record under.
pub const KEEP_WARM_CLIENT: &str = "llm-hub/keep-warm";
/// The harness a keep-warm ping classifies as. Pings are not user requests.
pub const KEEP_WARM_HARNESS: &str = "llm-hub-keep-warm";

/// Default for `LLM_HUB_MEDIA_FALLBACK_VISION_MODEL`: a free local vision model.
pub const DEFAULT_MEDIA_FALLBACK_VISION_MODEL: &str = "llama_swap/muse-glimmer-30b";
/// Default for `LLM_HUB_MEDIA_FALLBACK_MAX_ITEM_BYTES`: the encoded size of one media item.
pub const DEFAULT_MEDIA_FALLBACK_MAX_ITEM_BYTES: usize = 20 * 1024 * 1024;
/// Default for `LLM_HUB_MEDIA_FALLBACK_MAX_ITEMS`: model calls per request.
pub const DEFAULT_MEDIA_FALLBACK_MAX_ITEMS: usize = 16;
/// Default for `LLM_HUB_MEDIA_FALLBACK_TIMEOUT_MS`: a local model may need to load first.
pub const DEFAULT_MEDIA_FALLBACK_TIMEOUT_MS: u64 = 120_000;
/// The `client` signature that media fallback model calls record under.
pub const MEDIA_FALLBACK_CLIENT: &str = "llm-hub/media-fallback";
/// Media texts kept in memory. The store keeps every one.
pub const MEDIA_FALLBACK_CACHE_ENTRIES: usize = 1_024;
