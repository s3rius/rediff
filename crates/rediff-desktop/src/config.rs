//! Config loading and saving — the desktop mirror of `rediff-cli`'s
//! config rules. The core never reads config from disk; this module is
//! the frontend's boundary: file location, first-run template, env
//! overrides, the LLM completeness gate, and writing the `[llm]` section
//! back from Settings without touching the rest of the document.

use std::collections::HashMap;
use std::env;
use std::fs;
use std::io::{self, Write as _};
use std::path::{Path, PathBuf};

use rediff_core::config::{LLMApiType, RediffConfig};
use rig::completion::Effort as Reasoning;
use secrecy::{ExposeSecret, SecretString};

/// The default template, embedded from the CLI's crate root — one source
/// of truth, so the file a first run writes and the languages the CLI
/// defines can never drift.
const DEFAULT_CONFIG_TEMPLATE: &[u8] = include_bytes!("../../../config.default.toml");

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
        // The user's file overrides the embedded defaults, field by
        // field: a minimal `[llm]`-only config still gets every
        // default language server, and a partial `[lsp.<name>]`
        // entry keeps the rest of its default table.
        Some(raw) => match merge_config(&raw) {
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

/// The user's config merged over the embedded defaults: tables
/// merge recursively (so a partial `[llm]` or `[lsp.<name>]` keeps
/// the default values it does not mention), everything else —
/// scalars and arrays — is replaced by the user's value. The
/// merged document is what gets deserialized, so a config that
/// only sets an API key still carries every default server.
///
/// One section opts out of that merge: the Settings screen's server
/// editor writes the whole `[lsp]` table it shows and marks the file
/// with `lsp_managed = true`. A managed list is complete as written —
/// the built-in defaults do not ride into it — so removing a server
/// (or clearing one of its fields) in the editor actually sticks,
/// instead of the merge restoring the default underneath. A hand
/// written config carries no marker and keeps merging as before.
fn merge_config(user_raw: &str) -> Result<RediffConfig, toml::de::Error> {
    let raw =
        std::str::from_utf8(DEFAULT_CONFIG_TEMPLATE).expect("the embedded default config is UTF-8");
    let mut base: toml::Table =
        toml::from_str(raw).expect("the embedded default config parses as a table");
    let overlay: toml::Table = toml::from_str(user_raw)?;
    if overlay.get(LSP_MANAGED_KEY).and_then(toml::Value::as_bool) == Some(true) {
        base.remove("lsp");
    }
    merge_table(&mut base, overlay);
    let merged = toml::to_string(&base).expect("the merged config serializes");
    toml::from_str(&merged)
}

/// The top-level marker the server editor writes: `true` means the
/// file's `[lsp]` table is the complete server list, and the built-in
/// defaults do not merge into it.
const LSP_MANAGED_KEY: &str = "lsp_managed";

/// Recursively merge `overlay` into `base`: nested tables merge,
/// every other value replaces.
fn merge_table(base: &mut toml::Table, overlay: toml::Table) {
    for (key, value) in overlay {
        match (base.get_mut(&key), value) {
            (Some(toml::Value::Table(base_table)), toml::Value::Table(overlay_table)) => {
                merge_table(base_table, overlay_table);
            }
            (_, value) => {
                base.insert(key, value);
            }
        }
    }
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
        Err(err) => tracing::warn!("cannot write the default config {}: {err}", path.display()),
    }
}

/// The fields the run still needs: all three non-empty, or the startup
/// gate holds the app in Settings until they are filled. Both the gate
/// and the settings form's Save validate through this one list.
pub fn missing_fields(config: &RediffConfig) -> Vec<String> {
    missing_llm_fields(
        &config.llm.base_url,
        config.llm.api_key.expose_secret(),
        &config.llm.model,
    )
}

/// The LLM fields a configuration needs to be complete: all three
/// non-empty, in the order the notifications list them.
pub fn missing_llm_fields(base_url: &str, api_key: &str, model: &str) -> Vec<String> {
    let mut missing = Vec::new();
    if base_url.is_empty() {
        missing.push("base_url".to_owned());
    }
    if api_key.is_empty() {
        missing.push("api_key".to_owned());
    }
    if model.is_empty() {
        missing.push("model".to_owned());
    }
    missing
}

/// Persist the LLM section: parse the existing document, rewrite only the
/// `[llm]` keys, serialize the whole thing back. The `[[lsp]]` entries and
/// every other section ride through untouched. A missing file gets the
/// embedded template first. Env overrides are *not* written — they stay a
/// per-run affair; the file records what the user typed. The write is
/// atomic — a temp file renamed over the target — so an interrupted save
/// never leaves a truncated config behind.
pub fn save_llm(
    path: &Path,
    api_type: LLMApiType,
    base_url: &str,
    reasoning: Reasoning,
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
    // The enums serialize to exactly the TOML spellings the loader reads
    // back — no hand-rolled strings here.
    let api_type = toml_value(&api_type, path)?;
    let reasoning = toml_value(&reasoning, path)?;
    llm.insert("api_type".to_owned(), api_type);
    llm.insert("base_url".to_owned(), toml::Value::from(base_url));
    llm.insert("reasoning".to_owned(), reasoning);
    llm.insert("api_key".to_owned(), toml::Value::from(api_key));
    llm.insert("model".to_owned(), toml::Value::from(model));

    let serialized = toml::to_string(&document).map_err(|err| ConfigError::Write {
        path: path.to_path_buf(),
        source: io::Error::other(err),
    })?;
    write_atomic(path, &serialized)
}

/// Persist the `[lsp_timeouts]` section: parse the existing document,
/// rewrite only its two keys, serialize the whole thing back — the
/// same ride-through rule [`save_llm`] follows. A missing file gets
/// the embedded template first. The write is atomic, for the same
/// reason.
pub fn save_lsp_timeouts(
    path: &Path,
    startup_secs: f64,
    request_secs: f64,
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
    // A non-table `lsp_timeouts` entry is replaced wholesale — there
    // is nothing sensible to merge into.
    let timeouts = document
        .entry("lsp_timeouts")
        .or_insert_with(|| toml::Value::Table(toml::Table::new()));
    if !timeouts.is_table() {
        *timeouts = toml::Value::Table(toml::Table::new());
    }
    let Some(timeouts) = timeouts.as_table_mut() else {
        unreachable!("the entry was just normalized to a table")
    };
    timeouts.insert("startup_secs".to_owned(), toml::Value::from(startup_secs));
    timeouts.insert("request_secs".to_owned(), toml::Value::from(request_secs));

    let serialized = toml::to_string(&document).map_err(|err| ConfigError::Write {
        path: path.to_path_buf(),
        source: io::Error::other(err),
    })?;
    write_atomic(path, &serialized)
}

/// Persist the `[lsp_warmup]` section: parse the existing document,
/// rewrite its four keys, serialize the whole thing back — the same
/// ride-through rule [`save_llm`] follows. A missing file gets the
/// embedded template first. The write is atomic, for the same reason.
pub fn save_lsp_warmup(
    path: &Path,
    timeout_secs: f64,
    probe_timeout_secs: f64,
    probe_delay_secs: f64,
    symbolless_rounds: usize,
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
    let warmup = document
        .entry("lsp_warmup")
        .or_insert_with(|| toml::Value::Table(toml::Table::new()));
    if !warmup.is_table() {
        *warmup = toml::Value::Table(toml::Table::new());
    }
    let Some(warmup) = warmup.as_table_mut() else {
        unreachable!("the entry was just normalized to a table")
    };
    warmup.insert("timeout_secs".to_owned(), toml::Value::from(timeout_secs));
    warmup.insert(
        "probe_timeout_secs".to_owned(),
        toml::Value::from(probe_timeout_secs),
    );
    warmup.insert(
        "probe_delay_secs".to_owned(),
        toml::Value::from(probe_delay_secs),
    );
    warmup.insert(
        "symbolless_rounds".to_owned(),
        // The rounds come from the Settings form's usize; TOML integers
        // are i64, and a round count never comes close to the boundary.
        toml::Value::from(i64::try_from(symbolless_rounds).unwrap_or(i64::MAX)),
    );

    let serialized = toml::to_string(&document).map_err(|err| ConfigError::Write {
        path: path.to_path_buf(),
        source: io::Error::other(err),
    })?;
    write_atomic(path, &serialized)
}

/// One server of the Settings screen's language-server editor: the
/// parsed form of a `[lsp.<name>]` entry, ready to be written back. The
/// screen parses its input fields into these; [`save_lsp_servers`]
/// serializes them.
#[derive(Debug)]
pub struct LspServerDraft {
    /// The server's name — the `[lsp.<name>]` key.
    pub name: String,
    pub cmd: Vec<String>,
    pub file_extensions: Vec<String>,
    pub root_markers: Vec<String>,
    pub language_ids: HashMap<String, String>,
}

/// Persist the whole `[lsp]` table from `servers`, replacing whatever
/// the file carried, and mark the file `lsp_managed = true` so the
/// built-in defaults do not merge back into it — a server removed here
/// stays removed, and a field cleared here stays clear. Every other
/// section rides through untouched; a missing file gets the embedded
/// template first; the write is atomic.
pub fn save_lsp_servers(path: &Path, servers: &[LspServerDraft]) -> Result<(), ConfigError> {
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

    let mut lsp = toml::Table::new();
    for server in servers {
        let mut entry = toml::Table::new();
        entry.insert(
            "cmd".to_owned(),
            toml::Value::Array(string_array(&server.cmd)),
        );
        entry.insert(
            "file_extensions".to_owned(),
            toml::Value::Array(string_array(&server.file_extensions)),
        );
        entry.insert(
            "root_markers".to_owned(),
            toml::Value::Array(string_array(&server.root_markers)),
        );
        let mut language_ids = toml::Table::new();
        for (extension, language_id) in &server.language_ids {
            language_ids.insert(extension.clone(), toml::Value::from(language_id.clone()));
        }
        entry.insert("language_ids".to_owned(), toml::Value::Table(language_ids));
        lsp.insert(server.name.clone(), toml::Value::Table(entry));
    }
    document.insert("lsp".to_owned(), toml::Value::Table(lsp));
    // The marker the merge reads: the list above is complete, the
    // built-in defaults do not ride into it.
    document.insert(LSP_MANAGED_KEY.to_owned(), toml::Value::from(true));

    let serialized = toml::to_string(&document).map_err(|err| ConfigError::Write {
        path: path.to_path_buf(),
        source: io::Error::other(err),
    })?;
    write_atomic(path, &serialized)
}

/// A `Vec<String>` as a TOML array of strings.
fn string_array(values: &[String]) -> Vec<toml::Value> {
    values
        .iter()
        .map(|value| toml::Value::from(value.clone()))
        .collect()
}

/// Persist the `[github]` section: parse the existing document, rewrite
/// its `token` key, serialize the whole thing back — the same
/// ride-through rule [`save_llm`] follows. A blank value removes the key
/// rather than writing an empty string, so clearing the field in the
/// Settings screen genuinely turns the token off. A missing file gets the
/// embedded template first; the write is atomic.
pub fn save_github(path: &Path, token: &str) -> Result<(), ConfigError> {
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
    let github = document
        .entry("github")
        .or_insert_with(|| toml::Value::Table(toml::Table::new()));
    if !github.is_table() {
        *github = toml::Value::Table(toml::Table::new());
    }
    let Some(github) = github.as_table_mut() else {
        unreachable!("the entry was just normalized to a table")
    };
    set_or_remove(github, "token", token);

    let serialized = toml::to_string(&document).map_err(|err| ConfigError::Write {
        path: path.to_path_buf(),
        source: io::Error::other(err),
    })?;
    write_atomic(path, &serialized)
}

/// Insert `key` with `value` when it is non-blank, remove it when blank.
fn set_or_remove(table: &mut toml::Table, key: &str, value: &str) {
    let trimmed = value.trim();
    if trimmed.is_empty() {
        table.remove(key);
    } else {
        table.insert(key.to_owned(), toml::Value::from(trimmed.to_owned()));
    }
}

/// Serialize a config enum to its TOML value — the serde rename is the
/// only spelling that matters, and a failure here would mean the derive
/// and the loader disagree.
fn toml_value<T: serde::Serialize>(value: &T, path: &Path) -> Result<toml::Value, ConfigError> {
    toml::Value::try_from(value).map_err(|err| ConfigError::Write {
        path: path.to_path_buf(),
        source: io::Error::other(err),
    })
}

/// Write `contents` over `path` atomically: a temp file in the same
/// directory, renamed over the target — an interrupted write never leaves
/// a truncated file behind (the same rule the comments file follows).
fn write_atomic(path: &Path, contents: &str) -> Result<(), ConfigError> {
    let Some(dir) = path.parent() else {
        return Err(ConfigError::Write {
            path: path.to_path_buf(),
            source: io::Error::other("the config path has no parent directory"),
        });
    };
    let mut tmp = tempfile::NamedTempFile::new_in(dir).map_err(|source| ConfigError::Write {
        path: path.to_path_buf(),
        source,
    })?;
    tmp.write_all(contents.as_bytes())
        .map_err(|source| ConfigError::Write {
            path: path.to_path_buf(),
            source,
        })?;
    fs::rename(tmp.path(), path).map_err(|source| ConfigError::Write {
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

    #[test]
    fn a_minimal_user_config_inherits_the_default_servers() {
        let config = merge_config(
            r#"
            [llm]
            api_type = "openai"
            base_url = "https://chat.example.stream/v1"
            reasoning = "low"
            api_key = "secret"
            model = "any-lol"
            "#,
        )
        .expect("the minimal config merges");
        // The user's LLM wins…
        assert_eq!(config.llm.model, "any-lol");
        assert_eq!(config.llm.base_url, "https://chat.example.stream/v1");
        assert_eq!(config.llm.reasoning, Reasoning::Low);
        // …and every default language server comes along.
        assert!(
            !config.lsp.is_empty(),
            "the defaults must supply the servers"
        );
        assert_eq!(
            config.lsp["rust-analyzer"].cmd,
            ["rust-analyzer".to_owned()]
        );
        assert_eq!(
            config.lsp["rust-analyzer"].file_extensions,
            ["rs".to_owned()]
        );
    }

    #[test]
    fn a_partial_server_entry_keeps_its_default_fields() {
        let config = merge_config(
            r#"
            [llm]
            api_type = "openai"
            base_url = "https://example.test/v1"
            reasoning = "low"
            api_key = "secret"
            model = "m"

            [lsp.rust-analyzer]
            cmd = ["/opt/custom/rust-analyzer"]
            "#,
        )
        .expect("the partial config merges");
        let rust = &config.lsp["rust-analyzer"];
        assert_eq!(rust.cmd, ["/opt/custom/rust-analyzer".to_owned()]);
        // The fields the user did not mention stay default.
        assert_eq!(rust.file_extensions, ["rs".to_owned()]);
        assert!(rust.root_markers.contains(&"Cargo.toml".to_owned()));
        // Untouched servers ride along too.
        assert!(config.lsp.contains_key("gopls"));
    }

    #[test]
    fn a_new_server_entry_is_added_alongside_the_defaults() {
        let config = merge_config(
            r#"
            [llm]
            api_type = "openai"
            base_url = "https://example.test/v1"
            reasoning = "low"
            api_key = "secret"
            model = "m"

            [lsp.my-server]
            cmd = ["my-server", "--stdio"]
            file_extensions = ["foo"]
            root_markers = [".git"]
            language_ids = {}
            "#,
        )
        .expect("the config with a new server merges");
        assert_eq!(
            config.lsp["my-server"].cmd,
            ["my-server".to_owned(), "--stdio".to_owned()]
        );
        assert_eq!(config.lsp["my-server"].file_extensions, ["foo".to_owned()]);
        assert!(config.lsp.contains_key("rust-analyzer"));
    }

    #[test]
    fn missing_llm_fields_lists_every_empty_field() {
        assert!(
            missing_llm_fields("https://x", "k", "m").is_empty(),
            "a complete configuration lists nothing missing"
        );
        let missing = missing_llm_fields("", "", "");
        assert_eq!(missing, vec!["base_url", "api_key", "model"]);
    }

    #[test]
    fn save_llm_rewrites_the_section_and_leaves_the_rest_alone() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("config.toml");
        fs::write(
            &path,
            r"[llm]
api_type = 'openai'
base_url = 'https://old.example/v1'
reasoning = 'low'
api_key = 'old-key'
model = 'old-model'

[lsp.rust-analyzer]
cmd = ['rust-analyzer']
file_extensions = ['rs']
root_markers = ['Cargo.toml']
language_ids = {}
",
        )
        .expect("writes");

        save_llm(
            &path,
            LLMApiType::Antropic,
            "https://new.example/v1",
            Reasoning::High,
            "new-key",
            "new-model",
        )
        .expect("saves");

        // The file still parses, the `[llm]` section carries the new
        // values, and everything else rode through untouched.
        let raw = fs::read_to_string(&path).expect("reads");
        let config: RediffConfig = toml::from_str(&raw).expect("the saved config parses");
        assert_eq!(config.llm.api_type, LLMApiType::Antropic);
        assert_eq!(config.llm.reasoning, Reasoning::High);
        assert_eq!(config.llm.base_url, "https://new.example/v1");
        assert_eq!(config.llm.model, "new-model");
        // The `[lsp.rust-analyzer]` table rides through untouched.
        assert_eq!(
            config.lsp["rust-analyzer"].cmd,
            ["rust-analyzer".to_owned()]
        );
        assert_eq!(
            config.lsp["rust-analyzer"].file_extensions,
            ["rs".to_owned()]
        );
    }

    #[test]
    fn save_lsp_timeouts_rewrites_the_section_and_leaves_the_rest_alone() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("config.toml");
        fs::write(
            &path,
            r"[llm]
api_type = 'openai'
base_url = 'https://old.example/v1'
reasoning = 'low'
api_key = 'old-key'
model = 'old-model'

[lsp.rust-analyzer]
cmd = ['rust-analyzer']
file_extensions = ['rs']
root_markers = ['Cargo.toml']
language_ids = {}
",
        )
        .expect("writes");

        save_lsp_timeouts(&path, 0.5, 0.2).expect("saves");

        // The file still parses, the timeouts carry the new values, and
        // everything else rode through untouched.
        let raw = fs::read_to_string(&path).expect("reads");
        let config: RediffConfig = toml::from_str(&raw).expect("the saved config parses");
        assert_eq!(config.lsp_timeouts.startup_secs, 0.5);
        assert_eq!(config.lsp_timeouts.request_secs, 0.2);
        assert_eq!(config.llm.model, "old-model");
        assert_eq!(
            config.lsp["rust-analyzer"].cmd,
            ["rust-analyzer".to_owned()]
        );

        // A second save rewrites the same section in place.
        save_lsp_timeouts(&path, 12.0, 7.5).expect("saves again");
        let raw = fs::read_to_string(&path).expect("reads");
        let config: RediffConfig = toml::from_str(&raw).expect("the saved config parses");
        assert_eq!(config.lsp_timeouts.startup_secs, 12.0);
        assert_eq!(config.lsp_timeouts.request_secs, 7.5);
    }

    #[test]
    fn save_lsp_timeouts_writes_the_template_when_the_file_is_missing() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("config.toml");

        save_lsp_timeouts(&path, 3.0, 1.0).expect("saves");

        let raw = fs::read_to_string(&path).expect("reads");
        let config: RediffConfig = toml::from_str(&raw).expect("the saved config parses");
        assert_eq!(config.lsp_timeouts.startup_secs, 3.0);
        assert_eq!(config.lsp_timeouts.request_secs, 1.0);
        // The template's servers came along with the generated file.
        assert!(config.lsp.contains_key("rust-analyzer"));
    }

    /// A config file carrying an LLM section and a server, for the
    /// ride-through checks.
    const RIDES_THROUGH: &str = r"[llm]
api_type = 'openai'
base_url = 'https://old.example/v1'
reasoning = 'low'
api_key = 'old-key'
model = 'old-model'

[lsp.rust-analyzer]
cmd = ['rust-analyzer']
file_extensions = ['rs']
root_markers = ['Cargo.toml']
language_ids = {}
";

    #[test]
    fn save_lsp_warmup_rewrites_the_section_and_leaves_the_rest_alone() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("config.toml");
        fs::write(&path, RIDES_THROUGH).expect("writes");

        save_lsp_warmup(&path, 90.0, 2.5, 0.1, 4).expect("saves");

        let raw = fs::read_to_string(&path).expect("reads");
        let config: RediffConfig = toml::from_str(&raw).expect("the saved config parses");
        assert_eq!(config.lsp_warmup.timeout_secs, 90.0);
        assert_eq!(config.lsp_warmup.probe_timeout_secs, 2.5);
        assert_eq!(config.lsp_warmup.probe_delay_secs, 0.1);
        assert_eq!(config.lsp_warmup.symbolless_rounds, 4);
        // Everything else rode through.
        assert_eq!(config.llm.model, "old-model");
        assert_eq!(
            config.lsp_timeouts,
            rediff_core::config::LspTimeouts::default()
        );
    }

    #[test]
    fn save_github_rewrites_the_section_and_leaves_the_rest_alone() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("config.toml");
        fs::write(&path, RIDES_THROUGH).expect("writes");

        save_github(&path, "ghp_token").expect("saves");

        let raw = fs::read_to_string(&path).expect("reads");
        let config: RediffConfig = toml::from_str(&raw).expect("the saved config parses");
        assert_eq!(
            config
                .github
                .token
                .as_ref()
                .map(secrecy::ExposeSecret::expose_secret),
            Some("ghp_token")
        );
        // Everything else rode through.
        assert_eq!(config.llm.model, "old-model");
        assert!(config.lsp.contains_key("rust-analyzer"));
    }

    #[test]
    fn save_github_omits_a_blank_token_so_clearing_turns_it_off() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("config.toml");
        fs::write(&path, RIDES_THROUGH).expect("writes");

        save_github(&path, "ghp_token").expect("saves");
        // Clearing the field removes the key — the file no longer
        // carries a (blank) token.
        save_github(&path, "").expect("saves again");

        let raw = fs::read_to_string(&path).expect("reads");
        let config: RediffConfig = toml::from_str(&raw).expect("the saved config parses");
        assert!(config.github.token.is_none());
        assert!(!raw.contains("token"), "the blank key is gone: {raw}");
    }

    /// A server draft for the save tests.
    fn draft(name: &str, cmd: &[&str]) -> LspServerDraft {
        LspServerDraft {
            name: name.to_owned(),
            cmd: cmd.iter().map(std::string::ToString::to_string).collect(),
            file_extensions: vec!["rs".to_owned()],
            root_markers: vec!["Cargo.toml".to_owned()],
            language_ids: HashMap::new(),
        }
    }

    #[test]
    fn save_lsp_servers_writes_the_whole_table_and_the_marker() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("config.toml");
        fs::write(&path, RIDES_THROUGH).expect("writes");

        let mut language_ids = HashMap::new();
        language_ids.insert("rs".to_owned(), "rust".to_owned());
        let servers = vec![
            LspServerDraft {
                language_ids,
                ..draft("my-server", &["my-server", "--stdio"])
            },
            draft("other", &["other"]),
        ];
        save_lsp_servers(&path, &servers).expect("saves");

        let raw = fs::read_to_string(&path).expect("reads");
        // The marker is there, and the table is exactly what was given —
        // the pre-existing rust-analyzer entry is gone.
        assert!(raw.contains("lsp_managed = true"), "{raw}");
        let config: RediffConfig = toml::from_str(&raw).expect("the saved config parses");
        assert_eq!(config.lsp.len(), 2);
        assert!(!config.lsp.contains_key("rust-analyzer"));
        assert_eq!(
            config.lsp["my-server"].cmd,
            ["my-server".to_owned(), "--stdio".to_owned()]
        );
        assert_eq!(
            config.lsp["my-server"].language_ids.get("rs"),
            Some(&"rust".to_owned())
        );
        // The LLM section rode through.
        assert_eq!(config.llm.model, "old-model");
    }

    #[test]
    fn a_managed_server_list_keeps_removals_and_clears() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("config.toml");

        // A managed list carrying one server with no extensions: the
        // merge must not restore the built-in defaults underneath it.
        save_lsp_servers(
            &path,
            &[LspServerDraft {
                file_extensions: vec![],
                ..draft("only", &["only"])
            }],
        )
        .expect("saves");

        let raw = fs::read_to_string(&path).expect("reads");
        let config = merge_config(&raw).expect("the managed config merges");
        // Only the written server stands — `rust-analyzer` and its
        // friends did not ride back in, and the cleared field stayed
        // clear.
        assert_eq!(config.lsp.len(), 1);
        assert!(config.lsp.contains_key("only"));
        assert_eq!(config.lsp["only"].file_extensions, Vec::<String>::new());
    }

    #[test]
    fn an_unmanaged_config_still_merges_the_defaults() {
        // Without the marker, a partial server entry keeps the default
        // servers — the pre-existing behavior, unchanged.
        let config = merge_config(
            r"[lsp.custom]
cmd = ['custom']
file_extensions = ['cu']
root_markers = []
language_ids = {}
",
        )
        .expect("merges");
        assert!(config.lsp.contains_key("custom"));
        assert!(config.lsp.contains_key("rust-analyzer"));
    }

    #[test]
    fn a_saved_server_list_round_trips_through_the_loader() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("config.toml");
        fs::write(&path, RIDES_THROUGH).expect("writes");

        let servers = vec![
            draft("alpha", &["alpha", "--flag"]),
            draft("beta", &["beta"]),
        ];
        save_lsp_servers(&path, &servers).expect("saves");

        // The loader (merge over the template) reads back exactly the
        // written list — the managed marker keeps the defaults out.
        let raw = fs::read_to_string(&path).expect("reads");
        let config = merge_config(&raw).expect("merges");
        assert_eq!(config.lsp.len(), 2);
        assert_eq!(
            config.lsp["alpha"].cmd,
            ["alpha".to_owned(), "--flag".to_owned()]
        );
        assert_eq!(config.lsp["beta"].root_markers, ["Cargo.toml".to_owned()]);
    }
}
