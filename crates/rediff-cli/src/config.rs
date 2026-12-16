//! Config loading — a frontend concern (PLAN.md §6): the core never reads
//! config from disk, it just receives a populated [`RediffConfig`].
//!
//! The file lives at the XDG config location (`~/.config/rediff/config.toml`),
//! `REDIFF_CONFIG` overrides the path, and the `REDIFF_LLM_*` env vars
//! override individual values (env > file). Parse errors are frontend-only.

use std::env;
use std::fs;
use std::io;
use std::path::PathBuf;

use rediff_core::{ApiType, DiffsConfig, LlmConfig, Reasoning, RediffConfig};
use secrecy::SecretString;
use thiserror::Error;

use crate::xdg;

/// Where config loading can fail.
#[derive(Debug, Error)]
pub enum ConfigError {
    #[error("cannot determine the config directory (is HOME set?)")]
    NoConfigDir,
    #[error("config file not found: {path} (REDIFF_CONFIG points at it — it must exist)")]
    Missing { path: PathBuf },
    #[error("cannot read config {path}: {source}")]
    Read {
        path: PathBuf,
        #[source]
        source: io::Error,
    },
    #[error("invalid config {path}: {source}")]
    Parse {
        path: PathBuf,
        #[source]
        source: toml::de::Error,
    },
}

/// The config for this run: the file (when present) plus env overrides (§6).
pub fn load() -> Result<RediffConfig, ConfigError> {
    let from_env = env::var("REDIFF_CONFIG")
        .ok()
        .filter(|value| !value.is_empty());
    let path = match &from_env {
        Some(path) => PathBuf::from(path),
        None => xdg::project_dirs()
            .map(|dirs| dirs.config_dir().join("config.toml"))
            .ok_or(ConfigError::NoConfigDir)?,
    };

    // An explicit REDIFF_CONFIG must exist; the default location may be
    // absent — a mechanical-only diff needs no config at all.
    let raw = match fs::read_to_string(&path) {
        Ok(raw) => Some(raw),
        Err(err) if err.kind() == io::ErrorKind::NotFound => None,
        Err(source) => return Err(ConfigError::Read { path, source }),
    };
    let mut config = match raw {
        Some(raw) => toml::from_str(&raw).map_err(|source| ConfigError::Parse { path, source })?,
        None if from_env.is_some() => return Err(ConfigError::Missing { path }),
        None => {
            tracing::warn!("no config at {} — using defaults", path.display());
            defaults()
        }
    };

    apply_overrides(
        &mut config,
        env::var("REDIFF_LLM_API_KEY").ok(),
        env::var("REDIFF_LLM_BASE_URL").ok(),
        env::var("REDIFF_LLM_MODEL").ok(),
    );
    Ok(config)
}

/// Env overrides (§6): each non-empty `REDIFF_LLM_*` wins over the file.
fn apply_overrides(
    config: &mut RediffConfig,
    api_key: Option<String>,
    base_url: Option<String>,
    model: Option<String>,
) {
    if let Some(api_key) = api_key.filter(|value| !value.is_empty()) {
        config.llm.api_key = SecretString::from(api_key);
    }
    if let Some(base_url) = base_url.filter(|value| !value.is_empty()) {
        config.llm.base_url = base_url;
    }
    if let Some(model) = model.filter(|value| !value.is_empty()) {
        config.llm.model = model;
    }
}

/// The stand-in for a missing default config: nothing routes to an LSP
/// server, and the LLM defaults to `OpenAI`'s official endpoint — so
/// mechanical-only diffs still run end to end, and an LLM-needing diff
/// fails with a provider error rather than a confusing empty URL.
fn defaults() -> RediffConfig {
    RediffConfig {
        llm: LlmConfig {
            api_type: ApiType::OpenAi,
            base_url: "https://api.openai.com/v1".to_owned(),
            reasoning: Reasoning::Medium,
            api_key: SecretString::default(),
            model: String::new(),
        },
        diffs: DiffsConfig { max_tokens: None },
        lsp: Vec::new(),
        no_lsp: false,
    }
}

#[cfg(test)]
mod tests {
    use rediff_core::LspConfig;
    use secrecy::ExposeSecret;

    use super::*;

    #[test]
    fn env_overrides_win_over_the_file() {
        let mut config = defaults();
        config.llm.api_key = SecretString::from("file-key");
        config.llm.base_url = "https://file.example/v1".to_owned();
        config.llm.model = "file-model".to_owned();

        apply_overrides(
            &mut config,
            Some("env-key".to_owned()),
            Some("https://env.example/v1".to_owned()),
            Some("env-model".to_owned()),
        );

        assert_eq!(config.llm.api_key.expose_secret(), "env-key");
        assert_eq!(config.llm.base_url, "https://env.example/v1");
        assert_eq!(config.llm.model, "env-model");
    }

    #[test]
    fn absent_and_empty_overrides_leave_the_file_alone() {
        let mut config = defaults();
        config.llm.api_key = SecretString::from("file-key");

        apply_overrides(&mut config, None, Some(String::new()), None);

        assert_eq!(config.llm.api_key.expose_secret(), "file-key");
        assert_eq!(config.llm.base_url, "https://api.openai.com/v1");
    }

    #[test]
    fn defaults_are_usable_without_a_config_file() {
        let config = defaults();
        assert_eq!(config.lsp, Vec::<LspConfig>::new());
        assert_eq!(config.diffs.max_tokens, None);
        assert_eq!(config.llm.api_type, ApiType::OpenAi);
    }
}
