//! Config loading and saving — the desktop mirror of `rediff-cli`'s config
//! rules (§5.6 of the plan). The core never reads config from disk; this
//! module is the frontend's boundary: file location, first-run template,
//! env overrides, the LLM completeness gate, and writing the `[llm]`
//! section back from Settings without touching the rest of the document.

use std::env;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use rediff_core::RediffConfig;
use secrecy::{ExposeSecret, SecretString};

/// The default template, embedded from the CLI's crate root — one source
/// of truth, so the file a first run writes and the languages the CLI
/// defines can never drift.
const DEFAULT_CONFIG_TEMPLATE: &[u8] = include_bytes!("../../rediff-cli/config.default.toml");

/// Everything config loading can fail with. The UI surfaces these as
/// notifications; the app never refuses to start because of one.
#[derive(Debug, thiserror::Error)]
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
    #[error("cannot write config {path}: {source}")]
    Write {
        path: PathBuf,
        #[source]
        source: io::Error,
    },
}

/// The config file the app reads and writes: `$REDIFF_CONFIG` when set
/// (and required to exist), else XDG `config_dir()/rediff/config.toml`.
pub fn config_path() -> Result<PathBuf, ConfigError> {
    let from_env = env::var("REDIFF_CONFIG")
        .ok()
        .filter(|value| !value.is_empty());
    from_env.map_or_else(
        || {
            dirs::config_dir()
                .map(|dir| dir.join("rediff").join("config.toml"))
                .ok_or(ConfigError::NoConfigDir)
        },
        |path| Ok(PathBuf::from(path)),
    )
}

/// The config for this run: the file (when present — a first run at the
/// default location writes the embedded template there and parses it back)
/// plus the `REDIFF_LLM_*` env overrides. Mirrors `rediff-cli`'s loader.
pub fn load() -> Result<(RediffConfig, PathBuf), ConfigError> {
    let path = config_path()?;
    let from_env = env::var("REDIFF_CONFIG")
        .ok()
        .filter(|value| !value.is_empty());

    let raw = match fs::read_to_string(&path) {
        Ok(raw) => Some(raw),
        Err(err) if err.kind() == io::ErrorKind::NotFound => None,
        Err(source) => return Err(ConfigError::Read { path, source }),
    };
    let mut config = match raw {
        Some(raw) => match toml::from_str(&raw) {
            Ok(config) => config,
            Err(source) => return Err(ConfigError::Parse { path, source }),
        },
        None if from_env.is_some() => return Err(ConfigError::Missing { path }),
        None => {
            generate_default(&path);
            defaults()
        }
    };

    apply_overrides(
        &mut config,
        env::var("REDIFF_LLM_API_KEY").ok(),
        env::var("REDIFF_LLM_BASE_URL").ok(),
        env::var("REDIFF_LLM_MODEL").ok(),
    );
    Ok((config, path))
}

/// The stand-in for a first run whose template was just written: the
/// embedded template parsed — the LLM keeps the template's placeholders,
/// and the gate reports them as missing until they are filled in.
pub fn defaults() -> RediffConfig {
    let raw =
        std::str::from_utf8(DEFAULT_CONFIG_TEMPLATE).expect("the embedded default config is UTF-8");
    toml::from_str(raw).expect("the embedded default config matches the config shape")
}

/// Env overrides: each non-empty `REDIFF_LLM_*` wins over the file.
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

/// First run at the default location: write the documented template so
/// there is a file to edit. Failure is not fatal — the in-memory defaults
/// stand in for this run, and the gate reports what is missing.
fn generate_default(path: &Path) {
    if let Some(parent) = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        && let Err(err) = fs::create_dir_all(parent)
    {
        tracing::warn!("cannot create {}: {err}", parent.display());
        return;
    }
    match fs::write(path, DEFAULT_CONFIG_TEMPLATE) {
        Ok(()) => tracing::info!("wrote the default config to {}", path.display()),
        Err(err) => tracing::warn!(
            "cannot write the default config {}: {err}",
            path.display()
        ),
    }
}

/// The fields the run still needs (§5.6): all three non-empty, or the
/// startup gate holds the app in Settings until they are filled.
pub fn missing_fields(config: &RediffConfig) -> Vec<String> {
    let mut missing = Vec::new();
    if config.llm.base_url.is_empty() {
        missing.push("base_url".to_owned());
    }
    if config.llm.api_key.expose_secret().is_empty() {
        missing.push("api_key".to_owned());
    }
    if config.llm.model.is_empty() {
        missing.push("model".to_owned());
    }
    missing
}

/// Persist the LLM section: parse the existing document, rewrite only the
/// `[llm]` keys, serialize the whole thing back. The `[[lsp]]` entries and
/// every other section ride through untouched. A missing file gets the
/// embedded template first. Env overrides are *not* written — they stay a
/// per-run affair; the file records what the user typed.
pub fn save_llm(
    path: &Path,
    api_type: &str,
    base_url: &str,
    reasoning: &str,
    api_key: &str,
    model: &str,
) -> Result<(), ConfigError> {
    if !path.exists() {
        generate_default(path);
    }
    let raw = fs::read_to_string(path).map_err(|source| ConfigError::Read {
        path: path.to_path_buf(),
        source,
    })?;
    let mut document: toml::Table = raw.parse().map_err(|source| ConfigError::Parse {
        path: path.to_path_buf(),
        source,
    })?;
    // A non-table `llm` entry is replaced wholesale — there is nothing
    // sensible to merge into.
    let llm = document
        .entry("llm")
        .or_insert_with(|| toml::Value::Table(toml::Table::new()));
    if !llm.is_table() {
        *llm = toml::Value::Table(toml::Table::new());
    }
    let Some(llm) = llm.as_table_mut() else {
        unreachable!("the entry was just normalized to a table")
    };
    llm.insert("api_type".to_owned(), toml::Value::from(api_type));
    llm.insert("base_url".to_owned(), toml::Value::from(base_url));
    llm.insert("reasoning".to_owned(), toml::Value::from(reasoning));
    llm.insert("api_key".to_owned(), toml::Value::from(api_key));
    llm.insert("model".to_owned(), toml::Value::from(model));

    let serialized = toml::to_string(&document).map_err(|err| {
        ConfigError::Write {
            path: path.to_path_buf(),
            source: io::Error::other(err),
        }
    })?;
    fs::write(path, serialized).map_err(|source| ConfigError::Write {
        path: path.to_path_buf(),
        source,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn missing_fields_lists_the_placeholders() {
        let config = defaults();
        let missing = missing_fields(&config);
        assert!(missing.contains(&"api_key".to_owned()), "{missing:?}");
        assert!(missing.contains(&"model".to_owned()), "{missing:?}");
        assert!(!missing.contains(&"base_url".to_owned()), "{missing:?}");
    }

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
}