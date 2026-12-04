//! Configuration loading and project convention discovery.
//!
//! Precedence: built-in defaults < `~/.rpi/config.json` < `RPI_*` environment
//! variables < CLI flags. The CLI applies its own overrides after
//! [`Config::load`] returns.
//!
//! `base_url` is the API root *including* the version segment, e.g.
//! `https://api.openai.com/v1` or `http://localhost:11434/v1`. The provider
//! appends its endpoint path (`/chat/completions`, `/messages`).

pub mod conventions;
mod env;
mod presets;

use std::fs;
use std::path::Path;

use serde::{Deserialize, Serialize};

use crate::approval::ApprovalMode;
use crate::error::{Error, Result};

pub use env::{config_file_path, home_dir, load_dotenv};
pub use presets::{
    PROVIDER_ANTHROPIC, PROVIDER_DEEPSEEK, PROVIDER_MIMO, PROVIDER_MINIMAX, PROVIDER_OPENAI,
    default_base_url, default_model, suggested_models,
};

/// Runtime configuration for one `rpi` process.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(default)]
pub struct Config {
    /// `openai` (any OpenAI-compatible endpoint) or `anthropic`.
    pub provider: String,
    /// Model identifier passed verbatim to the provider.
    pub model: String,
    /// API root including the version segment. `None` uses the provider default.
    pub base_url: Option<String>,
    /// API key. `None` means "unauthenticated" (local servers such as Ollama).
    pub api_key: Option<String>,
    /// Overrides the built-in system prompt.
    pub system_prompt: Option<String>,
    pub max_tokens: u32,
    pub temperature: f64,
    /// Idle/read timeout for one HTTP exchange, in seconds.
    pub timeout_secs: u64,
    /// Enable the `bash` tool. Disabling this only drops `bash`; file tools (`write`/`edit`) remain available.
    pub allow_shell: bool,
    /// Proxy URL. `None` uses the environment (`HTTP(S)_PROXY`), an empty
    /// string or "none" disables proxying entirely.
    pub proxy: Option<String>,
    /// Override the model's context window size (tokens). `None` infers from provider/model.
    pub context_window: Option<u64>,
    /// Automatically prune/compact older turns before overflowing the context window.
    pub auto_compact: bool,
    /// Load project convention files (`AGENTS.md`, `.rpi/rules.md`, `.rpi/instructions.md`, `CLAUDE.md`).
    pub load_conventions: bool,
    /// Tool permission mode (`auto`, `ask`, or `read-only`).
    pub approval: ApprovalMode,
    /// Maximum automatic retries on transient provider errors (0..=5).
    pub max_retries: usize,
    /// Maximum provider round-trips per user turn (1..=200).
    pub max_steps: usize,
}

impl Default for Config {
    fn default() -> Self {
        Config {
            provider: PROVIDER_OPENAI.to_string(),
            // Empty means "use the provider's default model"; see `validate`.
            model: String::new(),
            base_url: None,
            api_key: None,
            system_prompt: None,
            max_tokens: 8192,
            temperature: 0.2,
            timeout_secs: 300,
            allow_shell: true,
            proxy: None,
            context_window: None,
            auto_compact: true,
            load_conventions: true,
            approval: ApprovalMode::default(),
            max_retries: 2,
            max_steps: 32,
        }
    }
}

#[derive(Deserialize)]
struct PartialConfig {
    provider: Option<String>,
    model: Option<String>,
    base_url: Option<String>,
    api_key: Option<String>,
    system_prompt: Option<String>,
    max_tokens: Option<u32>,
    temperature: Option<f64>,
    timeout_secs: Option<u64>,
    allow_shell: Option<bool>,
    proxy: Option<String>,
    context_window: Option<u64>,
    auto_compact: Option<bool>,
    load_conventions: Option<bool>,
    approval: Option<ApprovalMode>,
    max_retries: Option<usize>,
    max_steps: Option<usize>,
}

impl Config {
    /// Load defaults, then the config file at `$RPI_CONFIG` or
    /// `~/.rpi/config.json` (missing file is fine), then environment overrides.
    pub fn load() -> Result<Self> {
        Config::load_with_cli(None, None)
    }

    /// Load configuration with CLI `--provider` and `--model` overrides applied
    /// before resolving provider-specific API key fallbacks.
    pub fn load_with_cli(provider: Option<&str>, model: Option<&str>) -> Result<Self> {
        let mut config = Config::default();
        if let Some(path) = config_file_path() {
            // A default config file is optional; only an unreadable file that
            // actually exists is an error.
            if path.exists() {
                config.merge_file(&path)?;
            }
        }
        config.apply_env_with(|k| std::env::var(k).ok())?;
        if let Some(provider) = provider {
            config.provider = provider.to_string();
        }
        if let Some(model) = model {
            config.model = model.to_string();
        }
        config.apply_provider_key_fallback_with(|k| std::env::var(k).ok());
        Ok(config)
    }

    /// Merge a JSON config file over the current values, preserving fields
    /// omitted from the file.
    pub fn merge_file(&mut self, path: &Path) -> Result<()> {
        let text = fs::read_to_string(path).map_err(|e| {
            Error::Config(format!("cannot read config file {}: {e}", path.display()))
        })?;
        let parsed: PartialConfig = serde_json::from_str(&text)
            .map_err(|e| Error::Config(format!("invalid config file {}: {e}", path.display())))?;
        if let Some(v) = parsed.provider {
            self.provider = v;
        }
        if let Some(v) = parsed.model {
            self.model = v;
        }
        if let Some(v) = parsed.base_url {
            self.base_url = Some(v);
        }
        if let Some(v) = parsed.api_key {
            self.api_key = Some(v);
        }
        if let Some(v) = parsed.system_prompt {
            self.system_prompt = Some(v);
        }
        if let Some(v) = parsed.max_tokens {
            self.max_tokens = v;
        }
        if let Some(v) = parsed.temperature {
            self.temperature = v;
        }
        if let Some(v) = parsed.timeout_secs {
            self.timeout_secs = v;
        }
        if let Some(v) = parsed.allow_shell {
            self.allow_shell = v;
        }
        if let Some(v) = parsed.proxy {
            self.proxy = Some(v);
        }
        if let Some(v) = parsed.context_window {
            self.context_window = Some(v);
        }
        if let Some(v) = parsed.auto_compact {
            self.auto_compact = v;
        }
        if let Some(v) = parsed.load_conventions {
            self.load_conventions = v;
        }
        if let Some(v) = parsed.approval {
            self.approval = v;
        }
        if let Some(v) = parsed.max_retries {
            self.max_retries = v;
        }
        if let Some(v) = parsed.max_steps {
            self.max_steps = v;
        }
        Ok(())
    }

    /// Provider default API root (includes the version segment).
    pub fn effective_base_url(&self) -> String {
        let resolved = self
            .base_url
            .clone()
            .unwrap_or_else(|| default_base_url(&self.provider).to_string());
        resolved.trim_end_matches('/').to_string()
    }

    /// Validate the parts that would otherwise fail confusingly mid-request.
    pub fn validate(&mut self) -> Result<()> {
        self.provider = self.provider.trim().to_ascii_lowercase();
        match self.provider.as_str() {
            PROVIDER_OPENAI | PROVIDER_ANTHROPIC | PROVIDER_MIMO | PROVIDER_DEEPSEEK
            | PROVIDER_MINIMAX => {}
            other => {
                return Err(Error::Config(format!(
                    "unknown provider '{other}' (expected '{PROVIDER_OPENAI}', '{PROVIDER_ANTHROPIC}', '{PROVIDER_MIMO}', '{PROVIDER_DEEPSEEK}' or '{PROVIDER_MINIMAX}')"
                )));
            }
        }
        if self.model.trim().is_empty() {
            match default_model(&self.provider) {
                Some(model) => self.model = model.to_string(),
                None => {
                    return Err(Error::Config(
                        "no model configured; set --model, RPI_MODEL, or \"model\" in ~/.rpi/config.json"
                            .to_string(),
                    ));
                }
            }
        }
        self.model = self.model.trim().to_string();
        if self.max_tokens == 0 {
            return Err(Error::Config("max_tokens must be greater than 0".into()));
        }
        if !(0.0..=2.0).contains(&self.temperature) {
            return Err(Error::Config(
                "temperature must be between 0.0 and 2.0".into(),
            ));
        }
        self.timeout_secs = self.timeout_secs.clamp(1, 3600);
        self.max_retries = self.max_retries.min(5);
        self.max_steps = self.max_steps.clamp(1, 200);
        if let Some(window) = self.context_window
            && window < 4096
        {
            return Err(Error::Config(
                "context_window must be at least 4096 tokens".into(),
            ));
        }
        Ok(())
    }

    /// Context window size (tokens) for the active provider and model.
    pub fn effective_context_window(&self) -> u64 {
        self.context_window
            .unwrap_or_else(|| crate::context::default_context_window(&self.provider, &self.model))
    }

    /// System prompt sent on every request.
    pub fn effective_system_prompt(&self, cwd: &Path) -> String {
        self.system_prompt
            .clone()
            .unwrap_or_else(|| default_system_prompt(cwd))
    }

    /// System prompt combined with discovered project conventions, when enabled.
    pub fn effective_system_prompt_with_conventions(
        &self,
        cwd: &Path,
    ) -> (String, Vec<conventions::ConventionFile>) {
        let base = self.effective_system_prompt(cwd);
        if !self.load_conventions {
            return (base, Vec::new());
        }
        let loaded = conventions::load(cwd);
        if loaded.prompt_section.is_empty() {
            (base, Vec::new())
        } else {
            (format!("{base}\n\n{}", loaded.prompt_section), loaded.files)
        }
    }

    /// Whether proxying is disabled (empty or "none"/"off").
    pub fn proxy_disabled(&self) -> bool {
        self.proxy.as_deref().is_some_and(|raw| {
            matches!(
                raw.trim().to_ascii_lowercase().as_str(),
                "" | "none" | "off"
            )
        })
    }

    /// Single-line summary with the key masked.
    pub fn summary(&self) -> String {
        let key = match &self.api_key {
            Some(k) => {
                let chars: Vec<char> = k.chars().collect();
                if chars.len() > 8 {
                    let prefix: String = chars[..4].iter().collect();
                    let suffix: String = chars[chars.len() - 4..].iter().collect();
                    format!("{prefix}…{suffix}")
                } else {
                    "set".to_string()
                }
            }
            None => "none".to_string(),
        };
        format!(
            "provider={} model={} base_url={} api_key={} approval={} max_retries={}",
            self.provider,
            self.model,
            self.effective_base_url(),
            key,
            self.approval,
            self.max_retries
        )
    }
}

fn default_system_prompt(cwd: &Path) -> String {
    format!(
        "You are rpi, a terminal coding agent working directly in the user's repository.\n\
         \n\
         Working directory: {cwd}\n\
         Platform: {os}/{arch}\n\
         \n\
         Operating rules:\n\
         - Inspect before you edit: read the relevant files before proposing changes.\n\
         - Prefer the dedicated tools (read, edit, grep, find, ls) over shell one-liners.\n\
         - Keep edits minimal and consistent with the surrounding code.\n\
         - After changing code, run the project's own checks (tests, build, lint) and report results.\n\
         - Never invent command output. If a command failed, say so and show the relevant lines.\n\
         - Ask a short question when a requirement is genuinely ambiguous; otherwise pick the\n\
           obvious option and state what you assumed.\n\
         \n\
         Answer style: concise, concrete, no filler. Use Markdown in prose answers.",
        cwd = cwd.display(),
        os = std::env::consts::OS,
        arch = std::env::consts::ARCH,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn defaults_are_valid_and_self_consistent() {
        let mut config = Config::default();
        config.validate().unwrap();
        assert_eq!(config.effective_base_url(), "https://api.openai.com/v1");
        assert_eq!(config.model, "gpt-4o-mini");
        assert_eq!(config.approval, ApprovalMode::Ask);
    }

    #[test]
    fn mimo_provider_gets_its_own_endpoint_and_default_model() {
        let mut config = Config {
            provider: "mimo".into(),
            ..Config::default()
        };
        config.validate().unwrap();
        assert_eq!(
            config.effective_base_url(),
            "https://token-plan-cn.xiaomimimo.com/v1"
        );
        assert_eq!(config.model, "mimo-v2.6-pro");
    }

    #[test]
    fn deepseek_provider_gets_its_own_endpoint_and_default_model() {
        let mut config = Config {
            provider: "deepseek".into(),
            ..Config::default()
        };
        config.validate().unwrap();
        assert_eq!(config.effective_base_url(), "https://api.deepseek.com/v1");
        assert_eq!(config.model, "deepseek-flash");
    }

    #[test]
    fn minimax_provider_gets_its_own_endpoint_and_default_model() {
        let mut config = Config {
            provider: "minimax".into(),
            ..Config::default()
        };
        config.validate().unwrap();
        assert_eq!(
            config.effective_base_url(),
            "https://api.minimaxi.com/anthropic/v1"
        );
        assert_eq!(config.model, "MiniMax-M4");
    }

    #[test]
    fn explicit_model_survives_provider_defaults() {
        let mut config = Config {
            provider: "mimo".into(),
            model: "mimo-v2.6-flash".into(),
            ..Config::default()
        };
        config.validate().unwrap();
        assert_eq!(config.model, "mimo-v2.6-flash");
    }

    #[test]
    fn anthropic_requires_an_explicit_model() {
        let mut config = Config {
            provider: "anthropic".into(),
            ..Config::default()
        };
        let err = config.validate().unwrap_err().to_string();
        assert!(err.contains("no model configured"), "{err}");
    }

    #[test]
    fn dotenv_file_sets_values_without_overriding_them() {
        let dir = std::env::temp_dir().join(format!("rpi-dotenv-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join(".env");

        // Unique names so parallel tests cannot interfere.
        let fresh = "RPI_TEST_DOTENV_FRESH";
        let kept = "RPI_TEST_DOTENV_KEPT";
        // SAFETY: single-threaded use of these test-only variables.
        unsafe {
            std::env::remove_var(fresh);
            std::env::set_var(kept, "from-shell");
        }
        fs::write(
            &path,
            format!("{fresh}=from-file\nexport {kept}=from-file\n# comment\n"),
        )
        .unwrap();

        let loaded = load_dotenv(Some(&path)).unwrap();
        assert_eq!(loaded.as_deref(), Some(path.as_path()));
        assert_eq!(std::env::var(fresh).unwrap(), "from-file");
        // An existing variable wins over the file.
        assert_eq!(std::env::var(kept).unwrap(), "from-shell");

        unsafe {
            std::env::remove_var(fresh);
            std::env::remove_var(kept);
        }
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn missing_explicit_env_file_is_an_error() {
        let path = std::env::temp_dir().join("rpi-definitely-missing-env-file");
        let err = load_dotenv(Some(&path)).unwrap_err().to_string();
        assert!(err.contains("cannot load env file"), "{err}");
    }

    #[test]
    fn unknown_provider_is_rejected() {
        let mut config = Config {
            provider: "mystery".into(),
            ..Config::default()
        };
        let err = config.validate().unwrap_err().to_string();
        assert!(err.contains("unknown provider"), "{err}");
    }

    #[test]
    fn trailing_slash_is_trimmed_from_base_url() {
        let config = Config {
            base_url: Some("http://localhost:11434/v1/".into()),
            ..Config::default()
        };
        assert_eq!(config.effective_base_url(), "http://localhost:11434/v1");
    }

    #[test]
    fn summary_masks_the_key() {
        let config = Config {
            api_key: Some("sk-abcdefghijklmnop".into()),
            ..Config::default()
        };
        let summary = config.summary();
        assert!(summary.contains("sk-a"));
        assert!(!summary.contains("abcdefghijklmnop"));
    }

    #[test]
    fn anthropic_default_root_is_versioned() {
        assert_eq!(
            default_base_url(PROVIDER_ANTHROPIC),
            "https://api.anthropic.com/v1"
        );
    }

    #[test]
    fn file_merge_overrides_defaults() {
        let dir = std::env::temp_dir().join(format!("rpi-config-test-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("config.json");
        fs::write(&path, r#"{"provider":"anthropic","model":"claude-x"}"#).unwrap();
        let mut config = Config::default();
        config.merge_file(&path).unwrap();
        assert_eq!(config.provider, "anthropic");
        assert_eq!(config.model, "claude-x");
        // Fields absent from the file keep their defaults.
        assert_eq!(config.max_tokens, Config::default().max_tokens);
        fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn invalid_file_is_a_config_error() {
        let dir = std::env::temp_dir().join(format!("rpi-config-bad-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("config.json");
        fs::write(&path, "{not json}").unwrap();
        let mut config = Config::default();
        let err = config.merge_file(&path).unwrap_err().to_string();
        assert!(err.contains("invalid config file"), "{err}");
        fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn apply_env_allows_empty_and_case_insensitive_proxy_disable() {
        for raw in ["", "NONE", "Off", "  none  "] {
            let mut config = Config::default();
            config
                .apply_env_with(|key| (key == "RPI_PROXY").then(|| raw.to_string()))
                .unwrap();
            assert!(config.proxy_disabled(), "failed for proxy={raw:?}");
        }
    }

    #[test]
    fn cli_provider_override_selects_matching_fallback_key() {
        let lookup = |key: &str| match key {
            "OPENAI_API_KEY" => Some("sk-o".to_string()),
            "ANTHROPIC_API_KEY" => Some("sk-a".to_string()),
            "XIAOMI_TOKEN_PLAN_CN_API_KEY" => Some("tp-x".to_string()),
            "DEEPSEEK_API_KEY" => Some("sk-d".to_string()),
            "MINIMAX_CN_API_KEY" => Some("sk-cp-cn".to_string()),
            "MINIMAX_API_KEY" => Some("sk-cp-global".to_string()),
            _ => None,
        };

        let mut anthropic = Config::default();
        anthropic.apply_env_with(lookup).unwrap();
        anthropic.provider = "anthropic".to_string();
        anthropic.apply_provider_key_fallback_with(lookup);
        assert_eq!(anthropic.api_key.as_deref(), Some("sk-a"));

        let mut mimo = Config::default();
        mimo.apply_env_with(lookup).unwrap();
        mimo.provider = "MiMo".to_string();
        mimo.apply_provider_key_fallback_with(lookup);
        assert_eq!(mimo.api_key.as_deref(), Some("tp-x"));

        let mut deepseek = Config::default();
        deepseek.apply_env_with(lookup).unwrap();
        deepseek.provider = "DeepSeek".to_string();
        deepseek.apply_provider_key_fallback_with(lookup);
        assert_eq!(deepseek.api_key.as_deref(), Some("sk-d"));

        let mut minimax = Config::default();
        minimax.apply_env_with(lookup).unwrap();
        minimax.provider = "MiniMax".to_string();
        minimax.apply_provider_key_fallback_with(lookup);
        assert_eq!(minimax.api_key.as_deref(), Some("sk-cp-cn"));

        let mut minimax_fallback = Config {
            provider: "minimax".to_string(),
            ..Config::default()
        };
        minimax_fallback.apply_provider_key_fallback_with(|key| {
            (key == "MINIMAX_API_KEY").then(|| "sk-cp-global".to_string())
        });
        assert_eq!(minimax_fallback.api_key.as_deref(), Some("sk-cp-global"));
    }

    #[test]
    fn summary_handles_non_ascii_keys_without_panicking() {
        let config = Config {
            api_key: Some("你的密钥在这里测试用".into()),
            ..Config::default()
        };
        let summary = config.summary();
        assert!(summary.contains("你的密钥…里测试用"), "{summary}");
    }

    #[test]
    fn merge_file_preserves_existing_fields_not_in_json() {
        let dir = std::env::temp_dir().join(format!("rpi-config-merge-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("config.json");
        fs::write(&path, r#"{"model":"claude-x"}"#).unwrap();

        let mut config = Config {
            provider: "anthropic".to_string(),
            max_tokens: 4096,
            ..Config::default()
        };
        config.merge_file(&path).unwrap();
        assert_eq!(config.provider, "anthropic");
        assert_eq!(config.model, "claude-x");
        assert_eq!(config.max_tokens, 4096);
        fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn context_and_convention_env_vars_are_parsed_and_validated() {
        let mut config = Config::default();
        config
            .apply_env_with(|key| match key {
                "RPI_CONTEXT_WINDOW" => Some("65536".to_string()),
                "RPI_AUTO_COMPACT" => Some("false".to_string()),
                "RPI_LOAD_CONVENTIONS" => Some("0".to_string()),
                _ => None,
            })
            .unwrap();
        assert_eq!(config.context_window, Some(65536));
        assert_eq!(config.effective_context_window(), 65536);
        assert!(!config.auto_compact);
        assert!(!config.load_conventions);
        config.validate().unwrap();

        config.context_window = Some(1024);
        let err = config.validate().unwrap_err().to_string();
        assert!(err.contains("4096"), "{err}");

        let mut alias = Config::default();
        alias
            .apply_env_with(|key| (key == "RPI_CONTEXT_TOKENS").then(|| "32768".to_string()))
            .unwrap();
        assert_eq!(alias.context_window, Some(32768));
    }

    #[test]
    fn approval_and_retry_env_vars_are_parsed_and_clamped() {
        let mut config = Config::default();
        config
            .apply_env_with(|key| match key {
                "RPI_APPROVAL" => Some("read-only".to_string()),
                "RPI_MAX_RETRIES" => Some("99".to_string()),
                _ => None,
            })
            .unwrap();
        assert_eq!(config.approval, ApprovalMode::ReadOnly);
        config.validate().unwrap();
        assert_eq!(config.max_retries, 5);

        let mut bad = Config::default();
        let err = bad
            .apply_env_with(|key| (key == "RPI_APPROVAL").then(|| "invalid".to_string()))
            .unwrap_err()
            .to_string();
        assert!(err.contains("unknown approval mode"), "{err}");
    }
}
