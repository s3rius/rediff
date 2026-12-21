//! Config loading — a frontend concern: the core never reads config from
//! disk, it just receives a populated [`RediffConfig`].
//!
//! The file lives at `<dir>/config.toml`: the `--config` directory when
//! given, else the XDG config location (`~/.config/rediff`). The
//! `REDIFF_LLM_*` env vars override individual values (env > file). A
//! first run with no file at the default location writes the embedded
//! `config.default.toml` there — it defines the built-in language servers
//! for difft's languages; an explicitly given directory must already hold
//! the file. The run then demands a configured LLM: an empty credential
//! or model would only surface as a provider error deep inside the split,
//! so it fails here, at the boundary. Parse errors are frontend-only.

use std::env;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use rediff_core::config::RediffConfig;
use secrecy::{ExposeSecret, SecretString};
use thiserror::Error;

use crate::xdg;

/// Where config loading can fail.
#[derive(Debug, Error)]
pub enum ConfigError {
    #[error("cannot determine the config directory (is HOME set?)")]
    NoConfigDir,
    #[error(
        "config file not found: {path} — an explicitly given --config directory \
         must already hold one"
    )]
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
    #[error(
        "the LLM is not configured (missing: {missing}) — set it in {path} or via \
         REDIFF_LLM_API_KEY / REDIFF_LLM_BASE_URL / REDIFF_LLM_MODEL"
    )]
    LlmNotConfigured { path: PathBuf, missing: String },
}

/// The config for this run: `<dir>/config.toml` — `--config` when given,
/// else the XDG config location — plus the env overrides.
pub fn load(dir: Option<&Path>) -> Result<RediffConfig, ConfigError> {
    // The default location may be absent on a first run and bootstrap
    // itself; an explicit directory must already hold the file.
    let (dir, implicit) = match dir {
        Some(dir) => (dir.to_path_buf(), false),
        None => (
            xdg::project_dirs()
                .map(|dirs| dirs.config_dir().to_path_buf())
                .ok_or(ConfigError::NoConfigDir)?,
            true,
        ),
    };
    let (mut config, path) = load_dir(&dir, implicit)?;

    apply_overrides(
        &mut config,
        env::var("REDIFF_LLM_API_KEY").ok(),
        env::var("REDIFF_LLM_BASE_URL").ok(),
        env::var("REDIFF_LLM_MODEL").ok(),
    );
    ensure_llm_configured(&config, &path)?;
    Ok(config)
}

/// The config `dir` holds: parse its `config.toml`, or — only for the
/// implicit default location — write the embedded template there and
/// fall back to the defaults this run. Returns the parsed config and the
/// file it came from, for the error messages.
fn load_dir(dir: &Path, implicit: bool) -> Result<(RediffConfig, PathBuf), ConfigError> {
    let path = dir.join("config.toml");
    let raw = match fs::read_to_string(&path) {
        Ok(raw) => Some(raw),
        Err(err) if err.kind() == io::ErrorKind::NotFound => None,
        Err(source) => return Err(ConfigError::Read { path, source }),
    };
    let config = match raw {
        Some(raw) => match toml::from_str(&raw) {
            Ok(config) => config,
            Err(source) => return Err(ConfigError::Parse { path, source }),
        },
        None if !implicit => return Err(ConfigError::Missing { path }),
        None => {
            generate_default(&path);
            defaults()
        }
    };
    Ok((config, path))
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
/// stand in for this run, and [`ensure_llm_configured`] reports what is
/// missing.
fn generate_default(path: &Path) {
    // Rust 2024 let chains: a missing parent (a bare relative path) skips
    // straight to the write; a failed directory creation aborts the attempt.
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
        Err(err) => tracing::warn!("cannot write the default config {}: {err}", path.display()),
    }
}

/// The run needs a working LLM: an empty credential or model would only
/// surface as a provider error deep inside the split — far from its cause.
/// Fail at the boundary instead, listing what is missing and where to put
/// it. Env overrides have already been applied, so env-only setups pass.
fn ensure_llm_configured(config: &RediffConfig, path: &Path) -> Result<(), ConfigError> {
    let mut missing = Vec::new();
    if config.llm.base_url.is_empty() {
        missing.push("base_url");
    }
    if config.llm.api_key.expose_secret().is_empty() {
        missing.push("api_key");
    }
    if config.llm.model.is_empty() {
        missing.push("model");
    }
    if missing.is_empty() {
        return Ok(());
    }
    Err(ConfigError::LlmNotConfigured {
        path: path.to_owned(),
        missing: missing.join(", "),
    })
}

/// The default config written on a first run — embedded from
/// `config.default.toml` at the crate root, which defines the built-in
/// language servers for difft's languages. The written copy is what users
/// edit; this constant is only the template.
const DEFAULT_CONFIG_TEMPLATE: &[u8] = include_bytes!("../../../config.default.toml");

/// The stand-in for a first run whose template was just written: the
/// embedded template parsed — one source of truth, so the file on disk and
/// the config of this run can never drift. The LLM keeps the template's
/// placeholders — [`ensure_llm_configured`] rejects them until a credential
/// and a model are filled in, in the file or through the `REDIFF_LLM_*` env
/// vars.
fn defaults() -> RediffConfig {
    let raw =
        std::str::from_utf8(DEFAULT_CONFIG_TEMPLATE).expect("the embedded default config is UTF-8");
    toml::from_str(raw).expect("the embedded default config matches the config shape")
}

#[cfg(test)]
mod tests {
    use std::path::Path;
    use std::time::Duration;

    use rediff_core::config::{LLMApiType, LspTimeouts};
    use secrecy::ExposeSecret;

    use super::*;

    /// A minimal but complete user config: the LLM only, no servers.
    const MINIMAL_CONFIG: &str = r#"
        [llm]
        api_type = "openai"
        base_url = "https://chat.example.test/v1"
        reasoning = "low"
        api_key = "secret"
        model = "any-model"
    "#;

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
        assert!(matches!(config.llm.api_type, LLMApiType::OpenAI));
        // The template stands the timeouts at the documented defaults.
        assert_eq!(config.lsp_timeouts, LspTimeouts::default());
        assert_eq!(
            config.lsp_timeouts.startup_timeout(),
            Duration::from_secs(30)
        );
    }

    #[test]
    fn defaults_carry_the_built_in_language_servers() {
        // The embedded template defines servers for difft's languages —
        // spot-check the workhorses.
        let config = defaults();
        for filetype in [
            "rs", "py", "go", "ts", "cpp", "java", "rb", "sh", "tf", "json", "yaml",
        ] {
            assert!(
                config
                    .lsp
                    .values()
                    .any(|entry| entry.file_extensions.iter().any(|ft| ft == filetype)),
                "no built-in server for `{filetype}`"
            );
        }
    }

    #[test]
    fn document_store_servers_carry_their_language_ids() {
        // terraform-ls and tofu-ls answer queries only for files the
        // client opened — the built-in entries must map their filetypes
        // to languageIds, or every query fails with "document not found".
        let config = defaults();
        for (program, expected) in [
            (
                "terraform-ls",
                vec![("tf", "terraform"), ("tfvars", "terraform-vars")],
            ),
            (
                "tofu-ls",
                vec![
                    ("tf", "opentofu"),
                    ("tfvars", "opentofu-vars"),
                    ("tofu", "opentofu"),
                ],
            ),
        ] {
            let entry = config
                .lsp
                .values()
                .find(|entry| entry.cmd.first().is_some_and(|cmd| cmd == program))
                .unwrap_or_else(|| panic!("no built-in entry for {program}"));
            for (filetype, language_id) in expected {
                assert_eq!(
                    entry.language_ids.get(filetype),
                    Some(&language_id.to_string()),
                    "{program} is missing the {filetype} languageId"
                );
            }
        }
    }

    #[test]
    fn typescript_dialects_carry_their_language_ids() {
        // TSServer identifies a file's dialect by the languageId of the
        // opened document, not its extension: the raw extensions (tsx,
        // jsx, …) are not valid ids, and an unmapped one draws an
        // "Invalid languageId … Correcting to …" warning per file.
        let config = defaults();
        let entry = config
            .lsp
            .values()
            .find(|entry| {
                entry
                    .cmd
                    .first()
                    .is_some_and(|cmd| cmd == "typescript-language-server")
            })
            .expect("no built-in entry for typescript-language-server");
        for (filetype, language_id) in [
            ("js", "javascript"),
            ("mjs", "javascript"),
            ("cjs", "javascript"),
            ("jsx", "javascriptreact"),
            ("ts", "typescript"),
            ("mts", "typescript"),
            ("cts", "typescript"),
            ("tsx", "typescriptreact"),
        ] {
            assert_eq!(
                entry.language_ids.get(filetype),
                Some(&language_id.to_string()),
                "typescript-language-server is missing the {filetype} languageId"
            );
        }
    }

    #[test]
    fn generate_default_writes_the_template() {
        let dir = tempfile::tempdir().expect("tempdir");
        // A nested path: the parent directory is created on the way.
        let path = dir.path().join("rediff").join("config.toml");

        generate_default(&path);

        assert_eq!(fs::read(&path).expect("read"), DEFAULT_CONFIG_TEMPLATE);
    }

    #[test]
    fn an_explicit_directory_must_hold_the_file() {
        let dir = tempfile::tempdir().expect("tempdir");

        let err = load_dir(dir.path(), false).expect_err("must exist");
        assert!(matches!(err, ConfigError::Missing { .. }), "got {err}");
        assert!(err.to_string().contains("config.toml"), "{err}");
    }

    #[test]
    fn a_default_directory_bootstraps_the_template() {
        let dir = tempfile::tempdir().expect("tempdir");

        let (config, path) = load_dir(dir.path(), true).expect("bootstrapped");

        // The template now exists on disk, and this run stands at its
        // defaults — one source of truth.
        assert_eq!(fs::read(&path).expect("read"), DEFAULT_CONFIG_TEMPLATE);
        assert!(matches!(config.llm.api_type, LLMApiType::OpenAI));
        assert!(!config.lsp.is_empty());
    }

    #[test]
    fn a_config_directory_parses_its_file() {
        let dir = tempfile::tempdir().expect("tempdir");
        fs::write(dir.path().join("config.toml"), MINIMAL_CONFIG).expect("write");

        let (config, path) = load_dir(dir.path(), false).expect("parses");

        assert_eq!(path, dir.path().join("config.toml"));
        assert_eq!(config.llm.model, "any-model");
        assert_eq!(config.llm.api_key.expose_secret(), "secret");
        // No `[lsp]` section: the review runs without language servers.
        assert!(config.lsp.is_empty());
    }

    #[test]
    fn an_invalid_file_is_a_parse_error() {
        let dir = tempfile::tempdir().expect("tempdir");
        fs::write(dir.path().join("config.toml"), "this is not toml").expect("write");

        let err = load_dir(dir.path(), false).expect_err("invalid");
        assert!(matches!(err, ConfigError::Parse { .. }), "got {err}");
    }

    #[test]
    fn an_unconfigured_llm_is_rejected() {
        // `defaults()` holds the template's placeholders: empty key, model.
        let err = ensure_llm_configured(&defaults(), Path::new("/rediff/config.toml"))
            .expect_err("placeholders must not pass");
        let message = err.to_string();
        assert!(message.contains("api_key"), "{message}");
        assert!(message.contains("model"), "{message}");
        assert!(!message.contains("base_url"), "{message}");
    }

    #[test]
    fn a_configured_llm_passes() {
        let mut config = defaults();
        config.llm.api_key = SecretString::from("sk-test");
        config.llm.model = "test-model".to_owned();

        ensure_llm_configured(&config, Path::new("/rediff/config.toml")).expect("configured");
    }

    #[test]
    fn env_overrides_can_complete_the_template() {
        // Env alone satisfies the check: the file keeps its placeholders.
        let mut config = defaults();
        apply_overrides(
            &mut config,
            Some("env-key".to_owned()),
            None,
            Some("env-model".to_owned()),
        );

        ensure_llm_configured(&config, Path::new("/rediff/config.toml")).expect("env completes");
    }
}
