use std::{collections::HashMap, time::Duration};

use secrecy::SecretString;

#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Deserialize, serde::Serialize)]
#[serde(rename_all = "lowercase")]
pub enum LLMApiType {
    OpenAI,
    Antropic,
}

#[derive(Debug, Clone, serde::Deserialize)]
pub struct LLMConfig {
    pub api_type: LLMApiType,
    pub base_url: String,
    pub reasoning: rig::completion::Effort,
    pub api_key: SecretString,
    pub model: String,
    pub temperature: Option<f64>,
}

#[derive(Debug, Clone, serde::Deserialize)]
pub struct LSPConfig {
    pub cmd: Vec<String>,
    pub file_extensions: Vec<String>,
    pub root_markers: Vec<String>,
    pub language_ids: HashMap<String, String>,
}

/// Startup-timeout fallback, in seconds: a cold launch
/// (rust-analyzer's first index) can legitimately take a while.
pub const DEFAULT_LSP_STARTUP_SECS: f64 = 30.0;
/// Request-timeout fallback, in seconds.
///
/// A cold server can block a single query for the better part of a
/// minute — rust-analyzer answers an analysis request only once its
/// index of a few-GB workspace is ready, and under memory pressure
/// that takes a while — so the default leaves that headroom instead
/// of failing queries that would have answered.
pub const DEFAULT_LSP_REQUEST_SECS: f64 = 60.0;

/// Timeouts (seconds) of the language-server lifecycle, applied to
/// every server. Configurable per deployment — tests can drop them to
/// fractions of a second — through the `[lsp_timeouts]` section.
#[derive(Debug, Clone, PartialEq, serde::Deserialize)]
pub struct LspTimeouts {
    /// Seconds a server process gets to start and finish the
    /// `initialize` handshake.
    #[serde(default = "default_lsp_startup_secs")]
    pub startup_secs: f64,
    /// Seconds every request after startup gets before it counts as
    /// failed.
    #[serde(default = "default_lsp_request_secs")]
    pub request_secs: f64,
}

const fn default_lsp_startup_secs() -> f64 {
    DEFAULT_LSP_STARTUP_SECS
}

const fn default_lsp_request_secs() -> f64 {
    DEFAULT_LSP_REQUEST_SECS
}

impl Default for LspTimeouts {
    fn default() -> Self {
        Self {
            startup_secs: DEFAULT_LSP_STARTUP_SECS,
            request_secs: DEFAULT_LSP_REQUEST_SECS,
        }
    }
}

impl LspTimeouts {
    /// The startup timeout as a [`Duration`]: a non-positive or
    /// non-finite configured value falls back to the default rather
    /// than stalling (or instantly failing) every server.
    #[must_use]
    pub fn startup_timeout(&self) -> Duration {
        sanitize_secs(self.startup_secs, DEFAULT_LSP_STARTUP_SECS)
    }

    /// The per-request timeout as a [`Duration`], same fallback rule.
    #[must_use]
    pub fn request_timeout(&self) -> Duration {
        sanitize_secs(self.request_secs, DEFAULT_LSP_REQUEST_SECS)
    }
}

fn sanitize_secs(secs: f64, default: f64) -> Duration {
    if secs.is_finite() && secs > 0.0 {
        Duration::from_secs_f64(secs)
    } else {
        Duration::from_secs_f64(default)
    }
}

#[derive(Debug, Clone, serde::Deserialize)]
pub struct RediffConfig {
    pub llm: LLMConfig,
    /// Language servers are optional: a config with only `[llm]`
    /// reviews without LSP enrichment, which degrades gracefully.
    #[serde(default)]
    pub lsp: HashMap<String, LSPConfig>,
    /// Timeouts of the language-server lifecycle; a config without
    /// the `[lsp_timeouts]` section stands at the defaults.
    #[serde(default)]
    pub lsp_timeouts: LspTimeouts,
}

#[cfg(test)]
mod tests {
    use secrecy::ExposeSecret;

    use super::*;

    const SAMPLE: &str = r#"
        [llm]
        api_type = "openai"
        base_url = "https://api.example.test/v1"
        reasoning = "medium"
        api_key = "sk-test"
        model = "some-model"
        temperature = 0.2

        [lsp.rust]
        cmd = ["rust-analyzer"]
        file_extensions = ["rs"]
        root_markers = ["Cargo.toml", ".git"]
        language_ids = { rs = "rust" }
    "#;

    #[test]
    fn parses_a_full_config_file() {
        let config: RediffConfig = toml::from_str(SAMPLE).unwrap();
        assert!(matches!(config.llm.api_type, LLMApiType::OpenAI));
        assert_eq!(config.llm.base_url, "https://api.example.test/v1");
        assert_eq!(config.llm.model, "some-model");
        assert_eq!(config.llm.temperature, Some(0.2));
        assert_eq!(config.llm.api_key.expose_secret(), "sk-test");
        let rust = &config.lsp["rust"];
        assert_eq!(rust.cmd, vec!["rust-analyzer".to_string()]);
        assert_eq!(rust.file_extensions, vec!["rs".to_string()]);
        assert_eq!(
            rust.language_ids.get("rs").map(String::as_str),
            Some("rust")
        );
    }

    #[test]
    fn temperature_is_optional_and_antropic_spelling_is_accepted() {
        let config: RediffConfig = toml::from_str(
            &SAMPLE
                .replace("temperature = 0.2", "")
                .replace("\"openai\"", "\"antropic\""),
        )
        .unwrap();
        assert!(matches!(config.llm.api_type, LLMApiType::Antropic));
        assert_eq!(config.llm.temperature, None);
    }

    #[test]
    fn a_config_without_lsp_parses_with_no_servers() {
        // A minimal user config: just the LLM, no language servers.
        let config: RediffConfig = toml::from_str(
            r#"
            [llm]
            api_type = "openai"
            base_url = "https://chat.example.stream/v1"
            reasoning = "low"
            api_key = "secret"
            model = "any-lol"
            "#,
        )
        .unwrap();
        assert!(config.lsp.is_empty());
        assert_eq!(config.llm.model, "any-lol");
        assert_eq!(config.llm.temperature, None);
    }

    #[test]
    fn unknown_api_type_is_rejected() {
        let result: Result<RediffConfig, _> =
            toml::from_str(&SAMPLE.replace("\"openai\"", "\"gemini\""));
        assert!(result.is_err());
    }

    #[test]
    fn lsp_timeouts_stand_at_the_defaults_when_absent() {
        let config: RediffConfig = toml::from_str(SAMPLE).unwrap();
        assert_eq!(config.lsp_timeouts, LspTimeouts::default());
        assert_eq!(
            config.lsp_timeouts.startup_timeout(),
            Duration::from_secs(30)
        );
        assert_eq!(
            config.lsp_timeouts.request_timeout(),
            Duration::from_secs_f64(DEFAULT_LSP_REQUEST_SECS)
        );
    }

    #[test]
    fn lsp_timeouts_parse_from_the_config_file() {
        // Integer and fractional literals both land in the f64 fields.
        let config: RediffConfig = toml::from_str(
            r#"
            [llm]
            api_type = "openai"
            base_url = "https://api.example.test/v1"
            reasoning = "medium"
            api_key = "sk-test"
            model = "some-model"

            [lsp_timeouts]
            startup_secs = 30
            request_secs = 0.2
            "#,
        )
        .expect("the timeouts section parses");
        assert_eq!(config.lsp_timeouts.startup_secs, 30.0);
        assert_eq!(config.lsp_timeouts.request_secs, 0.2);
        assert_eq!(
            config.lsp_timeouts.request_timeout(),
            Duration::from_millis(200)
        );
    }

    #[test]
    fn partial_timeout_sections_keep_their_defaults() {
        let config: RediffConfig = toml::from_str(
            r#"
            [llm]
            api_type = "openai"
            base_url = "https://api.example.test/v1"
            reasoning = "medium"
            api_key = "sk-test"
            model = "some-model"

            [lsp_timeouts]
            request_secs = 2.5
            "#,
        )
        .expect("the partial section parses");
        assert_eq!(config.lsp_timeouts.startup_secs, DEFAULT_LSP_STARTUP_SECS);
        assert_eq!(config.lsp_timeouts.request_secs, 2.5);
    }

    #[test]
    fn timeout_accessors_fall_back_on_non_positive_values() {
        // Zero, negative, and NaN all stand at the defaults instead of
        // stalling (or instantly failing) every server.
        for bad in [0.0, -5.0, f64::NAN] {
            let timeouts = LspTimeouts {
                startup_secs: bad,
                request_secs: bad,
            };
            assert_eq!(timeouts.startup_timeout(), Duration::from_secs(30));
            assert_eq!(
                timeouts.request_timeout(),
                Duration::from_secs_f64(DEFAULT_LSP_REQUEST_SECS)
            );
        }
        let timeouts = LspTimeouts {
            startup_secs: 0.5,
            request_secs: 7.0,
        };
        assert_eq!(timeouts.startup_timeout(), Duration::from_millis(500));
        assert_eq!(timeouts.request_timeout(), Duration::from_secs(7));
    }
}
