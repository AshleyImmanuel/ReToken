use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct AppConfig {
    pub token_budget: usize,
    pub sandbox_mode: SandboxMode,
    /// Whether the exact-match request cache is enabled.
    pub cache_enabled: bool,
    /// Time-to-live for cache entries in seconds (0 = no expiry).
    pub cache_ttl_secs: u64,
    /// Maximum number of entries the cache will hold before evicting oldest.
    pub max_cache_entries: usize,
    /// Hard total memory limit for the cache in bytes before evicting oldest (default: 256MB).
    pub max_cache_bytes: usize,
    /// Whether terse mode persona injection is enabled (default: false to preserve model output quality).
    pub terse_mode: bool,
    /// Terse mode for Claude Code subagent requests only (default: false). Subagent replies are
    /// read by the main agent, so shortening them saves output tokens and the main agent's
    /// context without changing what the user reads.
    pub subagent_terse_mode: bool,
    /// Add a cache breakpoint after the `<system-reminder>` blocks Claude Code sends at the start
    /// of every conversation (main agent and subagents), so later sessions and sibling agents read
    /// them from the cache (default: true; only markers change).
    pub shared_preamble_breakpoint: bool,
    /// Move a Claude Code subagent's opening context (deferred tools, environment, skills)
    /// from after its task text into the system prompt, so sibling subagents share it in the
    /// prompt cache (default: true). Not done for the main agent: its context carries a
    /// per-session scratchpad path, so moving it ahead of the reminders would stop new sessions
    /// from reusing them. Decided per conversation on its first turn, so changing it only
    /// affects new conversations.
    pub subagent_context_lift: bool,
    /// Whether tool-output compression is enabled (default: true). Lossless (exact-duplicate
    /// removal) unless the client exposes a `*retoken_retrieve` tool, which also enables elision
    /// of large command/JSON output.
    pub compression_enabled: bool,
    /// Whether Contextual Compression and Retrieval (CCR) handle elision is enabled (default: false).
    pub ccr_enabled: bool,
    /// Whether exact duplicate tool output in one request may be replaced by a pointer to its earlier full copy.
    pub block_reuse_enabled: bool,
    /// Whether Anthropic prompt caching breakpoints and message reordering are injected (default: true).
    /// Breakpoints do not change what the model sees; they make repeated history billable at the cached rate.
    pub prompt_caching_enabled: bool,
    pub port: u16,

    /// Maximum request body size in bytes before returning 413 Payload Too Large (default: 10MB).
    pub max_request_body_bytes: usize,
    /// Maximum response body size in bytes before returning 502 Bad Gateway (default: 10MB).
    pub max_response_body_bytes: usize,
    /// Whether custom upstream URLs are allowed to target loopback, private, or local network hosts (default: false).
    pub allow_private_upstreams: bool,
    /// Explicit allowlist of permissible upstream host patterns (e.g. `["api.anthropic.com", "*.openai.com"]`). Empty allows any non-private host.
    pub allowed_upstream_hosts: Vec<String>,
    /// Upstream HTTP client request timeout in seconds (default: 60s).
    pub upstream_timeout_secs: u64,

    // Dynamic configurations replacing hardcoded logic
    pub persona_prompt: String,
    pub elision_note: String,
    pub anthropic_base_url: String,
    pub openai_base_url: String,
    /// Gemini API upstream for requests in the Gemini `generateContent` format.
    pub gemini_base_url: String,
    /// Upstream for `/chatgpt/...` requests: Codex signed in with a ChatGPT plan.
    pub chatgpt_base_url: String,
    /// What the running proxy does when a newer GitHub release exists (default: install).
    pub auto_update: AutoUpdate,
}

/// Background update policy of `retoken run` (`RETOKEN_AUTO_UPDATE`).
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, Default)]
#[serde(rename_all = "lowercase")]
pub enum AutoUpdate {
    /// Never check for updates.
    Off,
    /// Check daily and log when a newer release exists; `retoken update` installs it.
    Notify,
    /// Check daily; download, verify and install a newer release, then restart the proxy
    /// once in-flight requests have finished.
    #[default]
    Install,
}

impl std::str::FromStr for AutoUpdate {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s.trim().to_ascii_lowercase().as_str() {
            "off" | "false" | "0" | "no" => Ok(Self::Off),
            "notify" | "check" => Ok(Self::Notify),
            "install" | "on" | "true" | "1" | "yes" => Ok(Self::Install),
            other => Err(format!(
                "unknown auto-update mode '{other}' (use off, notify or install)"
            )),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, Default)]
pub enum SandboxMode {
    #[default]
    Native,
    Virtual,
}

fn parse_env_var<T: std::str::FromStr>(name: &str) -> Option<T> {
    if let Ok(val) = std::env::var(name) {
        match val.parse::<T>() {
            Ok(parsed) => Some(parsed),
            Err(_) => {
                tracing::warn!(
                    "Environment variable {} has invalid value '{}'. Ignoring and retaining previous value.",
                    name,
                    val
                );
                None
            }
        }
    } else {
        None
    }
}

/// Built-in defaults only. Environment variables are applied by [`AppConfig::load`], so
/// `default()` is deterministic and does not depend on the caller's environment.
impl Default for AppConfig {
    fn default() -> Self {
        Self {
            token_budget: 32_000,
            sandbox_mode: SandboxMode::Native,
            cache_enabled: true,
            cache_ttl_secs: 300,
            max_cache_entries: 1024,
            max_cache_bytes: 256 * 1024 * 1024,
            terse_mode: false,
            subagent_terse_mode: false,
            shared_preamble_breakpoint: true,
            subagent_context_lift: true,
            compression_enabled: true,
            ccr_enabled: false,
            block_reuse_enabled: false,
            prompt_caching_enabled: true,
            port: 8888,
            max_request_body_bytes: 10 * 1024 * 1024,
            max_response_body_bytes: 10 * 1024 * 1024,
            allow_private_upstreams: false,
            allowed_upstream_hosts: Vec::new(),
            upstream_timeout_secs: 60,
            persona_prompt: "[ReToken terse mode] Write prose replies tersely: answer first, then only the reasoning that matters. No greetings, filler, hedging, or recaps. Keep every fact, number, negation, warning, and caveat. Write code, commands, file contents, commit messages, and tool inputs normally, not tersely. If tool output was elided by ReToken, call the retrieval tool named in the marker instead of guessing.".to_string(),
            elision_note: "Elements elided by ReToken. Original recoverable via retoken_retrieve tool.".to_string(),
            anthropic_base_url: "https://api.anthropic.com".to_string(),
            openai_base_url: "https://api.openai.com".to_string(),
            gemini_base_url: "https://generativelanguage.googleapis.com".to_string(),
            chatgpt_base_url: "https://chatgpt.com/backend-api/codex".to_string(),
            auto_update: AutoUpdate::Install,
        }
    }
}

impl AppConfig {
    /// Loads configuration from `retoken.json`, `.retoken.json`, or `.retoken/config.json` if found,
    /// then overlays environment variables on top. Fails loudly if a found configuration file is malformed.
    pub fn load() -> anyhow::Result<Self> {
        let mut config = Self::load_from_file_or_default()?;
        config.apply_env_overrides();
        Ok(config)
    }

    fn load_from_file_or_default() -> anyhow::Result<Self> {
        let candidates = ["retoken.json", ".retoken.json", ".retoken/config.json"];
        for path in &candidates {
            if std::path::Path::new(path).exists() {
                let content = std::fs::read_to_string(path).map_err(|e| {
                    anyhow::anyhow!("Failed to read configuration file '{}': {}", path, e)
                })?;
                let config = serde_json::from_str::<AppConfig>(&content).map_err(|e| {
                    anyhow::anyhow!("Configuration file '{}' is malformed: {}", path, e)
                })?;
                tracing::info!("Loaded configuration from {}", path);
                return Ok(config);
            }
        }
        Ok(Self::default())
    }

    pub fn apply_env_overrides(&mut self) {
        if let Some(v) = parse_env_var("RETOKEN_TOKEN_BUDGET") {
            self.token_budget = v;
        }
        if let Some(v) = parse_env_var("RETOKEN_CACHE_ENABLED") {
            self.cache_enabled = v;
        }
        if let Some(v) = parse_env_var("RETOKEN_CACHE_TTL_SECS") {
            self.cache_ttl_secs = v;
        }
        if let Some(v) = parse_env_var("RETOKEN_MAX_CACHE_ENTRIES") {
            self.max_cache_entries = v;
        }
        if let Some(v) = parse_env_var("RETOKEN_MAX_CACHE_BYTES") {
            self.max_cache_bytes = v;
        }
        if let Some(v) = parse_env_var("RETOKEN_TERSE_MODE") {
            self.terse_mode = v;
        }
        if let Some(v) = parse_env_var("RETOKEN_SUBAGENT_TERSE_MODE") {
            self.subagent_terse_mode = v;
        }
        if let Some(v) = parse_env_var("RETOKEN_SHARED_PREAMBLE_BREAKPOINT") {
            self.shared_preamble_breakpoint = v;
        }
        if let Some(v) = parse_env_var("RETOKEN_SUBAGENT_CONTEXT_LIFT") {
            self.subagent_context_lift = v;
        }
        if let Some(v) = parse_env_var("RETOKEN_COMPRESSION_ENABLED") {
            self.compression_enabled = v;
        }
        if let Some(v) = parse_env_var("RETOKEN_CCR_ENABLED") {
            self.ccr_enabled = v;
        }
        if let Some(v) = parse_env_var("RETOKEN_BLOCK_REUSE_ENABLED") {
            self.block_reuse_enabled = v;
        }
        if let Some(v) = parse_env_var("RETOKEN_PROMPT_CACHING_ENABLED") {
            self.prompt_caching_enabled = v;
        }
        if let Some(v) = parse_env_var("RETOKEN_PORT") {
            self.port = v;
        }
        if let Some(v) = parse_env_var("RETOKEN_MAX_REQUEST_BODY_BYTES") {
            self.max_request_body_bytes = v;
        }
        if let Some(v) = parse_env_var("RETOKEN_MAX_RESPONSE_BODY_BYTES") {
            self.max_response_body_bytes = v;
        }
        if let Some(v) = parse_env_var("RETOKEN_ALLOW_PRIVATE_UPSTREAMS") {
            self.allow_private_upstreams = v;
        }
        if let Ok(hosts) = std::env::var("RETOKEN_ALLOWED_UPSTREAM_HOSTS") {
            self.allowed_upstream_hosts = hosts
                .split(',')
                .map(|item| item.trim().to_string())
                .filter(|item| !item.is_empty())
                .collect();
        }
        if let Some(v) = parse_env_var("RETOKEN_UPSTREAM_TIMEOUT_SECS") {
            self.upstream_timeout_secs = v;
        }
        if let Ok(v) = std::env::var("RETOKEN_PERSONA_PROMPT") {
            self.persona_prompt = v;
        }
        if let Ok(v) = std::env::var("RETOKEN_ELISION_NOTE") {
            self.elision_note = v;
        }
        if let Ok(v) = std::env::var("RETOKEN_ANTHROPIC_BASE_URL") {
            self.anthropic_base_url = v;
        }
        if let Ok(v) = std::env::var("RETOKEN_OPENAI_BASE_URL") {
            self.openai_base_url = v;
        }
        if let Ok(v) = std::env::var("RETOKEN_GEMINI_BASE_URL") {
            self.gemini_base_url = v;
        }
        if let Ok(v) = std::env::var("RETOKEN_CHATGPT_BASE_URL") {
            self.chatgpt_base_url = v;
        }
        if let Some(v) = parse_env_var("RETOKEN_AUTO_UPDATE") {
            self.auto_update = v;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn auto_update_modes_parse() {
        assert_eq!(AppConfig::default().auto_update, AutoUpdate::Install);
        assert_eq!("off".parse::<AutoUpdate>(), Ok(AutoUpdate::Off));
        assert_eq!("Notify".parse::<AutoUpdate>(), Ok(AutoUpdate::Notify));
        assert_eq!(" install ".parse::<AutoUpdate>(), Ok(AutoUpdate::Install));
        assert_eq!("false".parse::<AutoUpdate>(), Ok(AutoUpdate::Off));
        assert!("sometimes".parse::<AutoUpdate>().is_err());
        let from_file: AppConfig = serde_json::from_str(r#"{"auto_update": "notify"}"#).unwrap();
        assert_eq!(from_file.auto_update, AutoUpdate::Notify);
    }

    #[test]
    fn test_app_config_defaults() {
        let config = AppConfig::default();
        assert_eq!(config.port, 8888);
        assert!(!config.allow_private_upstreams);
        assert_eq!(config.max_request_body_bytes, 10 * 1024 * 1024);
        assert_eq!(config.max_response_body_bytes, 10 * 1024 * 1024);
        assert_eq!(config.max_cache_bytes, 256 * 1024 * 1024);
        assert!(
            !config.terse_mode,
            "terse_mode must be false by default to preserve quality"
        );
        assert!(
            config.compression_enabled,
            "compression_enabled is on by default (lossless without a retrieval tool)"
        );
        assert!(
            !config.ccr_enabled,
            "ccr_enabled must be false by default to avoid broken retrieval loops"
        );
        assert!(
            !config.block_reuse_enabled,
            "block reuse must require explicit opt-in"
        );
        assert!(
            config.prompt_caching_enabled,
            "prompt_caching_enabled is on by default"
        );
        assert_eq!(config.max_cache_bytes, 256 * 1024 * 1024);
        assert!(
            !config.terse_mode,
            "terse_mode must be false by default to preserve quality"
        );
        assert!(
            config.compression_enabled,
            "compression_enabled is on by default (lossless without a retrieval tool)"
        );
        assert!(
            !config.ccr_enabled,
            "ccr_enabled must be false by default to avoid broken retrieval loops"
        );
        assert!(
            config.prompt_caching_enabled,
            "prompt_caching_enabled is on by default"
        );
        assert_eq!(config.upstream_timeout_secs, 60);
        assert!(config.allowed_upstream_hosts.is_empty());
    }

    #[test]
    fn test_default_ignores_env_and_overrides_apply_it() {
        // Only this test touches RETOKEN_CACHE_TTL_SECS, so it cannot race other tests.
        std::env::set_var("RETOKEN_CACHE_TTL_SECS", "4242");
        let mut config = AppConfig::default();
        assert_eq!(
            config.cache_ttl_secs, 300,
            "default() must not read env vars"
        );
        config.apply_env_overrides();
        assert_eq!(config.cache_ttl_secs, 4242, "env overrides still apply");
        std::env::remove_var("RETOKEN_CACHE_TTL_SECS");
    }

    #[test]
    fn test_app_config_partial_json_deserialization() {
        let partial_json = r#"{"port": 9090, "upstream_timeout_secs": 120}"#;
        let loaded: AppConfig = serde_json::from_str(partial_json)
            .expect("Partial JSON configuration must succeed with serde defaults");
        assert_eq!(loaded.port, 9090);
        assert_eq!(loaded.upstream_timeout_secs, 120);
        assert_eq!(loaded.token_budget, 32_000);
        assert!(loaded.cache_enabled);
        assert_eq!(loaded.max_response_body_bytes, 10 * 1024 * 1024);
    }

    #[test]
    fn test_app_config_json_roundtrip() {
        let mut config = AppConfig::default();
        config.port = 9999;
        config.allowed_upstream_hosts = vec!["api.anthropic.com".into(), "*.openai.com".into()];

        let json = serde_json::to_string(&config).unwrap();
        let loaded: AppConfig = serde_json::from_str(&json).unwrap();
        assert_eq!(loaded.port, 9999);
        assert_eq!(loaded.allowed_upstream_hosts.len(), 2);
    }

    #[test]
    fn test_app_config_malformed_json_fails_loudly() {
        let malformed = "{ \"port\": \"not_a_number\", ";
        let res = serde_json::from_str::<AppConfig>(malformed);
        assert!(res.is_err(), "Malformed config JSON must return an Err");
    }
}
