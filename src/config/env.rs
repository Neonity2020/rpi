//! `.env` bootstrap, `RPI_*` environment overrides, and filesystem config paths.

use std::path::{Path, PathBuf};

use crate::approval::ApprovalMode;
use crate::error::{Error, Result};

use super::Config;
use super::presets::fallback_api_key_vars;

impl Config {
    /// Apply `RPI_*` environment overrides and provider key fallbacks.
    pub fn apply_env(&mut self) -> Result<()> {
        self.apply_env_with(|k| std::env::var(k).ok())?;
        self.apply_provider_key_fallback_with(|k| std::env::var(k).ok());
        Ok(())
    }

    /// Apply `RPI_*` overrides using a custom lookup function (without key fallbacks).
    pub(crate) fn apply_env_with(&mut self, get: impl Fn(&str) -> Option<String>) -> Result<()> {
        let nonempty = |key: &str| get(key).filter(|v| !v.trim().is_empty());

        if let Some(v) = nonempty("RPI_PROVIDER") {
            self.provider = v.to_ascii_lowercase();
        }
        if let Some(v) = nonempty("RPI_MODEL") {
            self.model = v;
        }
        if let Some(v) = nonempty("RPI_BASE_URL") {
            self.base_url = Some(v);
        }
        if let Some(v) = nonempty("RPI_API_KEY") {
            self.api_key = Some(v);
        }
        if let Some(v) = nonempty("RPI_SYSTEM_PROMPT") {
            self.system_prompt = Some(v);
        }
        if let Some(v) = nonempty("RPI_MAX_TOKENS") {
            self.max_tokens = parse_env("RPI_MAX_TOKENS", &v)?;
        }
        if let Some(v) = nonempty("RPI_TEMPERATURE") {
            self.temperature = parse_env("RPI_TEMPERATURE", &v)?;
        }
        if let Some(v) = nonempty("RPI_TIMEOUT_SECS") {
            self.timeout_secs = parse_env("RPI_TIMEOUT_SECS", &v)?;
        }
        // Preserve an explicit empty string (`RPI_PROXY=`) so it disables environment proxies.
        if let Some(v) = get("RPI_PROXY") {
            self.proxy = Some(v.trim().to_string());
        }
        if let Some(v) = nonempty("RPI_ALLOW_SHELL") {
            self.allow_shell = parse_bool(&v);
        }
        if let Some(v) = nonempty("RPI_CONTEXT_WINDOW") {
            self.context_window = Some(parse_env("RPI_CONTEXT_WINDOW", &v)?);
        } else if let Some(v) = nonempty("RPI_CONTEXT_TOKENS") {
            self.context_window = Some(parse_env("RPI_CONTEXT_TOKENS", &v)?);
        }
        if let Some(v) = nonempty("RPI_AUTO_COMPACT") {
            self.auto_compact = parse_bool(&v);
        }
        if let Some(v) = nonempty("RPI_LOAD_CONVENTIONS") {
            self.load_conventions = parse_bool(&v);
        }
        if let Some(v) = nonempty("RPI_APPROVAL") {
            self.approval = ApprovalMode::parse(&v)?;
        }
        if let Some(v) = nonempty("RPI_MAX_RETRIES") {
            self.max_retries = parse_env("RPI_MAX_RETRIES", &v)?;
        }
        if let Some(v) = nonempty("RPI_MAX_STEPS") {
            self.max_steps = parse_env("RPI_MAX_STEPS", &v)?;
        }
        Ok(())
    }

    /// If no key was configured, borrow the conventional provider variable.
    pub(crate) fn apply_provider_key_fallback_with(
        &mut self,
        get: impl Fn(&str) -> Option<String>,
    ) {
        if self.api_key.is_some() {
            return;
        }
        let provider = self.provider.trim().to_ascii_lowercase();
        for variable in fallback_api_key_vars(&provider) {
            if let Some(value) = get(variable).filter(|v| !v.trim().is_empty()) {
                self.api_key = Some(value);
                return;
            }
        }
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

fn parse_bool(value: &str) -> bool {
    matches!(
        value.trim().to_ascii_lowercase().as_str(),
        "1" | "true" | "yes" | "on"
    )
}
