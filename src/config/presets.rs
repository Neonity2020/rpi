//! Built-in provider identifiers, defaults, and API key fallback variables.

/// Provider identifiers understood by [`crate::provider::build`].
pub const PROVIDER_OPENAI: &str = "openai";
/// Anthropic Messages API.
pub const PROVIDER_ANTHROPIC: &str = "anthropic";
/// Xiaomi MiMo Token Plan (China cluster), speaking the OpenAI protocol.
pub const PROVIDER_MIMO: &str = "mimo";
/// DeepSeek, speaking the OpenAI protocol.
pub const PROVIDER_DEEPSEEK: &str = "deepseek";
/// MiniMax Token Plan / Coding Plan (China cluster), speaking the Anthropic Messages protocol.
pub const PROVIDER_MINIMAX: &str = "minimax";

/// Default API root for a provider (includes the version segment).
pub fn default_base_url(provider: &str) -> &'static str {
    match provider {
        PROVIDER_ANTHROPIC => "https://api.anthropic.com/v1",
        PROVIDER_MIMO => "https://token-plan-cn.xiaomimimo.com/v1",
        PROVIDER_DEEPSEEK => "https://api.deepseek.com/v1",
        PROVIDER_MINIMAX => "https://api.minimaxi.com/anthropic/v1",
        _ => "https://api.openai.com/v1",
    }
}

/// Default model id for a provider, if one is safe to assume.
pub fn default_model(provider: &str) -> Option<&'static str> {
    suggested_models(provider).first().copied()
}

/// Model ids offered by the model picker for a provider (default first).
pub fn suggested_models(provider: &str) -> &'static [&'static str] {
    match provider {
        PROVIDER_OPENAI => &["gpt-4o-mini"],
        PROVIDER_MIMO => &["mimo-v2.6-pro", "mimo-v2.6-flash"],
        PROVIDER_DEEPSEEK => &["deepseek-flash"],
        PROVIDER_MINIMAX => &["MiniMax-M4", "MiniMax-M3.1-Flash", "MiniMax-M2.7"],
        _ => &[],
    }
}

/// Environment variable names to check when `RPI_API_KEY` is unset.
pub(crate) fn fallback_api_key_vars(provider: &str) -> &'static [&'static str] {
    match provider {
        PROVIDER_ANTHROPIC => &["ANTHROPIC_API_KEY"],
        PROVIDER_MIMO => &["XIAOMI_TOKEN_PLAN_CN_API_KEY", "MIMO_API_KEY"],
        PROVIDER_DEEPSEEK => &["DEEPSEEK_API_KEY"],
        PROVIDER_MINIMAX => &["MINIMAX_CN_API_KEY", "MINIMAX_API_KEY"],
        _ => &["OPENAI_API_KEY"],
    }
}
