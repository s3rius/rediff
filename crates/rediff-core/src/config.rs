use std::{collections::HashMap, env, time::Duration};

use secrecy::{ExposeSecret as _, SecretString};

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

/// Readiness-probe deadline fallback, in seconds: the whole wait a
/// server's index load gets before rediff stops holding queries and lets
/// them through to a possibly-empty answer.
pub const DEFAULT_LSP_WARMUP_TIMEOUT_SECS: f64 = 60.0;
/// One probe request's patience fallback, in seconds.
pub const DEFAULT_LSP_PROBE_TIMEOUT_SECS: f64 = 5.0;
/// Pause-between-probes fallback, in seconds.
pub const DEFAULT_LSP_PROBE_DELAY_SECS: f64 = 0.5;
/// Clean-but-symbol-less rounds fallback: how many in a row convince the
/// probe the file defines nothing to ask about.
pub const DEFAULT_LSP_SYMBOLLESS_ROUNDS: usize = 3;

/// Timings of the readiness probe a server runs before it answers
/// analysis queries.
///
/// Configurable through the `[lsp_warmup]` section; a config without it
/// stands at the defaults. The probe is what rediff's warmup waits on:
/// a server still loading its project index answers a query with an
/// empty result, and a caller that asks once reads that silence as "no
/// definition here".
#[derive(Debug, Clone, Copy, PartialEq, serde::Deserialize)]
pub struct LspWarmup {
    /// Seconds the whole readiness probe gets before rediff gives up
    /// waiting and lets queries through to a possibly-empty answer.
    #[serde(default = "default_lsp_warmup_timeout_secs")]
    pub timeout_secs: f64,
    /// Seconds a single probe request gets before it counts as "not yet"
    /// rather than a failure — a server busy indexing may not answer.
    #[serde(default = "default_lsp_probe_timeout_secs")]
    pub probe_timeout_secs: f64,
    /// Seconds between probes — an index does not arrive between
    /// microseconds.
    #[serde(default = "default_lsp_probe_delay_secs")]
    pub probe_delay_secs: f64,
    /// How many clean-but-symbol-less rounds convince the probe the file
    /// defines nothing to ask about; a configured value below one counts
    /// as one.
    #[serde(default = "default_lsp_symbolless_rounds")]
    pub symbolless_rounds: usize,
}

const fn default_lsp_warmup_timeout_secs() -> f64 {
    DEFAULT_LSP_WARMUP_TIMEOUT_SECS
}

const fn default_lsp_probe_timeout_secs() -> f64 {
    DEFAULT_LSP_PROBE_TIMEOUT_SECS
}

const fn default_lsp_probe_delay_secs() -> f64 {
    DEFAULT_LSP_PROBE_DELAY_SECS
}

const fn default_lsp_symbolless_rounds() -> usize {
    DEFAULT_LSP_SYMBOLLESS_ROUNDS
}

impl Default for LspWarmup {
    fn default() -> Self {
        Self {
            timeout_secs: DEFAULT_LSP_WARMUP_TIMEOUT_SECS,
            probe_timeout_secs: DEFAULT_LSP_PROBE_TIMEOUT_SECS,
            probe_delay_secs: DEFAULT_LSP_PROBE_DELAY_SECS,
            symbolless_rounds: DEFAULT_LSP_SYMBOLLESS_ROUNDS,
        }
    }
}

impl LspWarmup {
    /// The overall readiness deadline as a [`Duration`]: a non-positive
    /// or non-finite configured value falls back to the default rather
    /// than stalling (or instantly giving up) on the wait.
    #[must_use]
    pub fn timeout(&self) -> Duration {
        sanitize_secs(self.timeout_secs, DEFAULT_LSP_WARMUP_TIMEOUT_SECS)
    }

    /// One probe request's patience as a [`Duration`], same fallback rule.
    #[must_use]
    pub fn probe_timeout(&self) -> Duration {
        sanitize_secs(self.probe_timeout_secs, DEFAULT_LSP_PROBE_TIMEOUT_SECS)
    }

    /// The pause between probes as a [`Duration`], same fallback rule.
    #[must_use]
    pub fn probe_delay(&self) -> Duration {
        sanitize_secs(self.probe_delay_secs, DEFAULT_LSP_PROBE_DELAY_SECS)
    }

    /// How many symbol-less rounds end the probe; a configured zero (or
    /// anything below one) counts as one.
    #[must_use]
    pub fn symbolless_rounds(&self) -> usize {
        self.symbolless_rounds.max(1)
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
    /// Timings of the readiness probe servers run before answering
    /// analysis queries; a config without the `[lsp_warmup]` section
    /// stands at the defaults.
    #[serde(default)]
    pub lsp_warmup: LspWarmup,
    /// The GitHub integration: a config without the `[github]`
    /// section stands at no token — the pull-request list stays off.
    #[serde(default)]
    pub github: GithubConfig,
}

/// The GitHub integration's settings: the token that unlocks the
/// pull-request list. A read-only personal access token is enough —
/// rediff only ever reads.
#[derive(Debug, Clone, Default, serde::Deserialize)]
pub struct GithubConfig {
    /// The token itself. Blank counts as unset.
    #[serde(default)]
    pub token: Option<SecretString>,
}

impl GithubConfig {
    /// The environment variable that overrides the configured token:
    /// a non-empty value wins over the inline `token`.
    pub const TOKEN_ENV: &str = "REDIFF_GITHUB_TOKEN";

    /// The token to use, `None` when no source holds one. The order of
    /// precedence: [`TOKEN_ENV`](Self::TOKEN_ENV), then the inline
    /// `token`. A blank value at any step counts as unset and falls
    /// through to the next source.
    #[must_use]
    pub fn resolve_token(&self) -> Option<SecretString> {
        Self::resolve_token_from(env::var(Self::TOKEN_ENV).ok(), self)
    }

    /// [`resolve_token`](Self::resolve_token) with the environment
    /// value handed in — the pure shape the tests drive without
    /// touching the process-wide environment.
    fn resolve_token_from(from_env: Option<String>, config: &Self) -> Option<SecretString> {
        if let Some(token) = from_env.filter(|value| !value.trim().is_empty()) {
            return Some(SecretString::from(token));
        }
        let token = config.token.as_ref()?.expose_secret().trim();
        if token.is_empty() {
            return None;
        }
        Some(SecretString::from(token.to_owned()))
    }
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

    #[test]
    fn lsp_warmup_stand_at_the_defaults_when_absent() {
        let config: RediffConfig = toml::from_str(SAMPLE).unwrap();
        assert_eq!(config.lsp_warmup, LspWarmup::default());
        assert_eq!(
            config.lsp_warmup.timeout(),
            Duration::from_secs_f64(DEFAULT_LSP_WARMUP_TIMEOUT_SECS)
        );
        assert_eq!(
            config.lsp_warmup.probe_timeout(),
            Duration::from_secs_f64(DEFAULT_LSP_PROBE_TIMEOUT_SECS)
        );
        assert_eq!(
            config.lsp_warmup.probe_delay(),
            Duration::from_secs_f64(DEFAULT_LSP_PROBE_DELAY_SECS)
        );
        assert_eq!(
            config.lsp_warmup.symbolless_rounds(),
            DEFAULT_LSP_SYMBOLLESS_ROUNDS
        );
    }

    #[test]
    fn lsp_warmup_parse_from_the_config_file() {
        // Integer and fractional literals both land in the f64 fields;
        // the round count lands in its usize field.
        let config: RediffConfig = toml::from_str(
            r#"
            [llm]
            api_type = "openai"
            base_url = "https://api.example.test/v1"
            reasoning = "medium"
            api_key = "sk-test"
            model = "some-model"

            [lsp_warmup]
            timeout_secs = 90
            probe_timeout_secs = 2.5
            probe_delay_secs = 0.1
            symbolless_rounds = 5
            "#,
        )
        .expect("the warmup section parses");
        assert_eq!(config.lsp_warmup.timeout_secs, 90.0);
        assert_eq!(config.lsp_warmup.probe_timeout_secs, 2.5);
        assert_eq!(config.lsp_warmup.probe_delay_secs, 0.1);
        assert_eq!(config.lsp_warmup.symbolless_rounds, 5);
        assert_eq!(config.lsp_warmup.timeout(), Duration::from_secs(90));
        assert_eq!(
            config.lsp_warmup.probe_timeout(),
            Duration::from_millis(2500)
        );
        assert_eq!(config.lsp_warmup.probe_delay(), Duration::from_millis(100));
        assert_eq!(config.lsp_warmup.symbolless_rounds(), 5);
    }

    #[test]
    fn partial_warmup_section_keeps_its_defaults() {
        let config: RediffConfig = toml::from_str(
            r#"
            [llm]
            api_type = "openai"
            base_url = "https://api.example.test/v1"
            reasoning = "medium"
            api_key = "sk-test"
            model = "some-model"

            [lsp_warmup]
            probe_delay_secs = 1.5
            "#,
        )
        .expect("the partial section parses");
        assert_eq!(
            config.lsp_warmup.timeout_secs,
            DEFAULT_LSP_WARMUP_TIMEOUT_SECS
        );
        assert_eq!(config.lsp_warmup.probe_delay_secs, 1.5);
        assert_eq!(
            config.lsp_warmup.symbolless_rounds,
            DEFAULT_LSP_SYMBOLLESS_ROUNDS
        );
    }

    #[test]
    fn warmup_accessors_fall_back_on_non_positive_values() {
        // Zero, negative, and NaN durations stand at the defaults rather
        // than stalling (or instantly giving up) the wait; a zero round
        // count counts as one.
        for bad in [0.0, -5.0, f64::NAN] {
            let warmup = LspWarmup {
                timeout_secs: bad,
                probe_timeout_secs: bad,
                probe_delay_secs: bad,
                symbolless_rounds: 0,
            };
            assert_eq!(
                warmup.timeout(),
                Duration::from_secs_f64(DEFAULT_LSP_WARMUP_TIMEOUT_SECS)
            );
            assert_eq!(
                warmup.probe_timeout(),
                Duration::from_secs_f64(DEFAULT_LSP_PROBE_TIMEOUT_SECS)
            );
            assert_eq!(
                warmup.probe_delay(),
                Duration::from_secs_f64(DEFAULT_LSP_PROBE_DELAY_SECS)
            );
            assert_eq!(warmup.symbolless_rounds(), 1);
        }
        let warmup = LspWarmup {
            timeout_secs: 12.0,
            probe_timeout_secs: 1.0,
            probe_delay_secs: 0.25,
            symbolless_rounds: 4,
        };
        assert_eq!(warmup.timeout(), Duration::from_secs(12));
        assert_eq!(warmup.probe_timeout(), Duration::from_secs(1));
        assert_eq!(warmup.probe_delay(), Duration::from_millis(250));
        assert_eq!(warmup.symbolless_rounds(), 4);
    }

    /// A `GithubConfig` built from its inline token.
    fn github(token: Option<&str>) -> GithubConfig {
        GithubConfig {
            token: token.map(SecretString::from),
        }
    }

    #[test]
    fn a_config_without_a_github_section_stands_at_no_token() {
        let config: RediffConfig = toml::from_str(
            r#"
            [llm]
            api_type = "openai"
            base_url = "https://api.example.test/v1"
            reasoning = "medium"
            api_key = "sk-test"
            model = "some-model"
            "#,
        )
        .expect("the minimal config parses");
        assert!(config.github.token.is_none());
    }

    #[test]
    fn the_github_section_parses_its_token() {
        let config: RediffConfig = toml::from_str(
            r#"
            [llm]
            api_type = "openai"
            base_url = "https://api.example.test/v1"
            reasoning = "medium"
            api_key = "sk-test"
            model = "some-model"

            [github]
            token = "ghp_test"
            "#,
        )
        .expect("the github section parses");
        assert_eq!(
            config
                .github
                .token
                .as_ref()
                .map(SecretString::expose_secret),
            Some("ghp_test")
        );
    }

    #[test]
    fn the_env_token_wins_over_the_inline_one() {
        let config = github(Some("inline-token"));

        // The env value stands in for `REDIFF_GITHUB_TOKEN` — the pure
        // shape the loader feeds it to.
        let resolved =
            GithubConfig::resolve_token_from(Some("env-token".to_owned()), &config).expect("token");
        assert_eq!(resolved.expose_secret(), "env-token");
        // Without one, the inline token answers.
        let resolved = GithubConfig::resolve_token_from(None, &config).expect("token");
        assert_eq!(resolved.expose_secret(), "inline-token");
    }

    #[test]
    fn blank_sources_count_as_unset() {
        // A blank env value falls through to the inline token…
        let config = github(Some("inline-token"));
        let resolved =
            GithubConfig::resolve_token_from(Some(String::new()), &config).expect("token");
        assert_eq!(resolved.expose_secret(), "inline-token");
        // …and a blank inline token resolves to nothing at all.
        assert!(GithubConfig::resolve_token_from(None, &github(Some("   "))).is_none());
        assert!(GithubConfig::resolve_token_from(None, &github(None)).is_none());
    }

    #[test]
    fn an_inline_token_resolves_trimmed() {
        let resolved =
            GithubConfig::resolve_token_from(None, &github(Some("  ghp_test  "))).expect("token");
        assert_eq!(resolved.expose_secret(), "ghp_test");
    }
}
