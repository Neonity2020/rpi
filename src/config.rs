//! Configuration loading.
//!
//! Precedence: built-in defaults < `~/.rpi/config.json` < `RPI_*` environment
//! variables < CLI flags. The CLI applies its own overrides after
//! [`Config::load`] returns.
//!
//! `base_url` is the API root *including* the version segment, e.g.
//! `https://api.openai.com/v1` or `http://localhost:11434/v1`. The provider
//! appends its endpoint path (`/chat/completions`, `/messages`).

use std::fs;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::error::{Error, Result};

/// Provider identifiers understood by [`crate::provider::build`].
pub const PROVIDER_OPENAI: &str = "openai";
/// Anthropic Messages API.
pub const PROVIDER_ANTHROPIC: &str = "anthropic";
/// Xiaomi MiMo Token Plan (China cluster), speaking the OpenAI protocol.
pub const PROVIDER_MIMO: &str = "mimo";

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
    /// Hard cap on provider round-trips per user turn.
    pub max_steps: usize,
    /// Idle/read timeout for one HTTP exchange, in seconds.
    pub timeout_secs: u64,
    /// Enable the `bash` tool. Disable for read-only review sessions.
    pub allow_shell: bool,
    /// Proxy URL. `None` uses the environment (`HTTP(S)_PROXY`), an empty
    /// string or "none" disables proxying entirely.
    pub proxy: Option<String>,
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
            max_steps: 32,
            timeout_secs: 300,
            allow_shell: true,
            proxy: None,
        }
    }
}

impl Config {
    /// Load defaults, then the config file at `$RPI_CONFIG` or
    /// `~/.rpi/config.json` (missing file is fine), then environment overrides.
    pub fn load() -> Result<Self> {
        let mut config = Config::default();
        if let Some(path) = config_file_path() {
            // A default config file is optional; only an unreadable file that
            // actually exists is an error.
            if path.exists() {
                config.merge_file(&path)?;
            }
        }
        config.apply_env()?;
        Ok(config)
    }

    /// Merge a JSON config file over the current values.
    pub fn merge_file(&mut self, path: &Path) -> Result<()> {
        let text = fs::read_to_string(path).map_err(|e| {
            Error::Config(format!("cannot read config file {}: {e}", path.display()))
        })?;
        let parsed: Config = serde_json::from_str(&text)
            .map_err(|e| Error::Config(format!("invalid config file {}: {e}", path.display())))?;
        *self = parsed;
        Ok(())
    }

    /// Apply `RPI_*` environment overrides.
    pub fn apply_env(&mut self) -> Result<()> {
        if let Some(v) = env_nonempty("RPI_PROVIDER") {
            self.provider = v.to_ascii_lowercase();
        }
        if let Some(v) = env_nonempty("RPI_MODEL") {
            self.model = v;
        }
        if let Some(v) = env_nonempty("RPI_BASE_URL") {
            self.base_url = Some(v);
        }
        if let Some(v) = env_nonempty("RPI_API_KEY") {
            self.api_key = Some(v);
        }
        if let Some(v) = env_nonempty("RPI_SYSTEM_PROMPT") {
            self.system_prompt = Some(v);
        }
        if let Some(v) = env_nonempty("RPI_MAX_TOKENS") {
            self.max_tokens = parse_env("RPI_MAX_TOKENS", &v)?;
        }
        if let Some(v) = env_nonempty("RPI_TEMPERATURE") {
            self.temperature = parse_env("RPI_TEMPERATURE", &v)?;
        }
        if let Some(v) = env_nonempty("RPI_MAX_STEPS") {
            self.max_steps = parse_env("RPI_MAX_STEPS", &v)?;
        }
        if let Some(v) = env_nonempty("RPI_TIMEOUT_SECS") {
            self.timeout_secs = parse_env("RPI_TIMEOUT_SECS", &v)?;
        }
        if let Some(v) = env_nonempty("RPI_PROXY") {
            self.proxy = Some(v);
        }
        if let Some(v) = env_nonempty("RPI_ALLOW_SHELL") {
            self.allow_shell =
                matches!(v.to_ascii_lowercase().as_str(), "1" | "true" | "yes" | "on");
        }
        self.apply_provider_key_fallback();
        Ok(())
    }

    /// If no key was configured, borrow the conventional provider variable.
    fn apply_provider_key_fallback(&mut self) {
        if self.api_key.is_some() {
            return;
        }
        let candidates: &[&str] = match self.provider.as_str() {
            PROVIDER_ANTHROPIC => &["ANTHROPIC_API_KEY"],
            PROVIDER_MIMO => &["XIAOMI_TOKEN_PLAN_CN_API_KEY", "MIMO_API_KEY"],
            _ => &["OPENAI_API_KEY"],
        };
        for variable in candidates {
            if let Some(value) = env_nonempty(variable) {
                self.api_key = Some(value);
                return;
            }
        }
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
            PROVIDER_OPENAI | PROVIDER_ANTHROPIC | PROVIDER_MIMO => {}
            other => {
                return Err(Error::Config(format!(
                    "unknown provider '{other}' (expected '{PROVIDER_OPENAI}', '{PROVIDER_ANTHROPIC}' or '{PROVIDER_MIMO}')"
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
        self.max_steps = self.max_steps.clamp(1, 512);
        self.timeout_secs = self.timeout_secs.clamp(1, 3600);
        Ok(())
    }

    /// System prompt sent on every request.
    pub fn effective_system_prompt(&self, cwd: &Path) -> String {
        self.system_prompt
            .clone()
            .unwrap_or_else(|| default_system_prompt(cwd))
    }

    /// Whether proxying is disabled (empty or "none"/"off").
    pub fn proxy_disabled(&self) -> bool {
        matches!(self.proxy.as_deref(), Some("") | Some("none") | Some("off"))
    }

    /// Single-line summary with the key masked.
    pub fn summary(&self) -> String {
        let key = match &self.api_key {
            Some(k) if k.len() > 8 => format!("{}…{}", &k[..4], &k[k.len() - 4..]),
            Some(_) => "set".to_string(),
            None => "none".to_string(),
        };
        format!(
            "provider={} model={} base_url={} api_key={}",
            self.provider,
            self.model,
            self.effective_base_url(),
            key
        )
    }
}

/// Default API root for a provider.
pub fn default_base_url(provider: &str) -> &'static str {
    match provider {
        PROVIDER_ANTHROPIC => "https://api.anthropic.com/v1",
        PROVIDER_MIMO => "https://token-plan-cn.xiaomimimo.com/v1",
        _ => "https://api.openai.com/v1",
    }
}

/// Default model id for a provider, if one is safe to assume.
pub fn default_model(provider: &str) -> Option<&'static str> {
    match provider {
        PROVIDER_OPENAI => Some("gpt-4o-mini"),
        PROVIDER_MIMO => Some("mimo-v2.6-pro"),
        _ => None,
    }
}

/// Load `.env` into the process environment.
///
/// With `explicit` set, that exact file is required (a missing file is an
/// error). Otherwise the nearest `.env` walking up from the working directory
/// is loaded, and a missing file is not an error. Existing environment
/// variables always win, so a shell `export` beats the file.
///
/// Returns the path that was loaded, if any.
pub fn load_dotenv(explicit: Option<&Path>) -> Result<Option<PathBuf>> {
    if let Some(path) = explicit {
        dotenvy::from_path(path)
            .map_err(|e| Error::Config(format!("cannot load env file {}: {e}", path.display())))?;
        return Ok(Some(path.to_path_buf()));
    }
    match dotenvy::dotenv() {
        Ok(path) => Ok(Some(path)),
        Err(dotenvy::Error::Io(error)) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(Error::Config(format!("cannot load .env: {error}"))),
    }
}

/// Path of the user config file.
pub fn config_file_path() -> Option<PathBuf> {
    if let Some(path) = env_nonempty("RPI_CONFIG") {
        return Some(PathBuf::from(path));
    }
    home_dir().map(|home| home.join(".rpi").join("config.json"))
}

/// Best-effort home directory lookup (`HOME`, then `USERPROFILE`).
pub fn home_dir() -> Option<PathBuf> {
    for var in ["HOME", "USERPROFILE"] {
        if let Some(value) = env_nonempty(var) {
            return Some(PathBuf::from(value));
        }
    }
    None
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

fn env_nonempty(key: &str) -> Option<String> {
    match std::env::var(key) {
        Ok(v) if !v.trim().is_empty() => Some(v),
        _ => None,
    }
}

fn parse_env<T: std::str::FromStr>(key: &str, value: &str) -> Result<T> {
    value
        .parse::<T>()
        .map_err(|_| Error::Config(format!("{key} has invalid value '{value}'")))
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
}
