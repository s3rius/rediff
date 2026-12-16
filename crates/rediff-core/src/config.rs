//! Configuration types.
//!
//! The core never reads config from disk — the frontend (CLI) populates
//! [`RediffConfig`] and passes it in. The derives only lock the TOML
//! shape (`snake_case` keys, `openai`/`anthropic`, `low`…`xhigh`);
//! `Serialize` mirrors `Deserialize` so the frontend can fold the whole
//! config into its cache keys — the API key excepted: secrecy refuses to
//! serialize it, and the credential changes no split result.

use std::collections::BTreeMap;

use secrecy::{ExposeSecret, SecretString};
use serde::{Deserialize, Serialize};

/// Everything the core needs to split a diff.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
pub struct RediffConfig {
    pub llm: LlmConfig,
    pub diffs: DiffsConfig,
    pub lsp: Vec<LspConfig>,
    /// Skip language servers entirely: every hunk becomes a standalone
    /// candidate and the LLM groups on file/line structure alone (the CLI
    /// sets it from `--no-lsp`). Absent in TOML ⇒ false.
    #[serde(default)]
    pub no_lsp: bool,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct LlmConfig {
    pub api_type: ApiType,
    pub base_url: String,
    pub reasoning: Reasoning,
    /// The provider credential — a `SecretString`: redacted in `Debug`
    /// output, refused by `Serialize`, zeroized on drop. It is skipped
    /// from serialization entirely: the cache key digests the config, and
    /// the credential changes no split result — rotating keys must not
    /// invalidate cached stacks.
    #[serde(skip_serializing)]
    pub api_key: SecretString,
    pub model: String,
}

/// Manual [`PartialEq`]/[`Eq`]: `SecretString` deliberately provides no
/// equality impl. The key compares on its exposed value — these
/// comparisons feed tests and cache bookkeeping, never an authentication
/// decision, so plain string equality is the right tool.
impl PartialEq for LlmConfig {
    fn eq(&self, other: &Self) -> bool {
        self.api_type == other.api_type
            && self.base_url == other.base_url
            && self.reasoning == other.reasoning
            && self.api_key.expose_secret() == other.api_key.expose_secret()
            && self.model == other.model
    }
}

impl Eq for LlmConfig {}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum ApiType {
    OpenAi,
    Anthropic,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Reasoning {
    Low,
    Medium,
    High,
    XHigh,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
pub struct DiffsConfig {
    /// Absent ⇒ unlimited (TOML has no `null`).
    pub max_tokens: Option<usize>,
}

/// One language server entry; Neovim-style `[[lsp]]` array of tables.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
pub struct LspConfig {
    /// Program + args (a list, not a string).
    pub cmd: Vec<String>,
    pub filetypes: Vec<String>,
    pub root_markers: Vec<String>,
    /// Extension → the LSP `languageId` the server expects for it, for
    /// `textDocument/didOpen`. Workspace-indexing servers (rust-analyzer,
    /// gopls, …) read the tree themselves and never need this — absent
    /// means rediff never `didOpen`s for the entry. Document-store
    /// servers do need it: the terraform-ls family only sees files the
    /// client opened, and rejects an extension as a `languageId` ("no
    /// feature found for language tf") — hence the explicit mapping.
    /// `BTreeMap` so serialization (the cache key) is deterministic.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub language_ids: BTreeMap<String, String>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_a_full_config() {
        let raw = r"
[llm]
api_type = 'openai'
base_url = 'https://example.com/v1'
reasoning = 'medium'
api_key  = 'sk-test'
model    = 'some-model'

[diffs]
max_tokens = 200000

[[lsp]]
cmd = ['rust-analyzer']
filetypes = ['rs']
root_markers = ['Cargo.toml']
";
        let config: RediffConfig =
            toml::from_str(raw).expect("config matches the locked TOML shape");
        assert_eq!(config.llm.api_type, ApiType::OpenAi);
        assert_eq!(config.llm.reasoning, Reasoning::Medium);
        assert_eq!(config.diffs.max_tokens, Some(200_000));
        assert_eq!(config.lsp.len(), 1);
        assert_eq!(config.lsp[0].cmd, ["rust-analyzer"]);
        assert_eq!(config.lsp[0].filetypes, ["rs"]);
        assert_eq!(config.lsp[0].root_markers, ["Cargo.toml"]);
    }

    #[test]
    fn omitted_max_tokens_means_unlimited() {
        let raw = r"
[llm]
api_type = 'anthropic'
base_url = 'https://example.com'
reasoning = 'xhigh'
api_key  = 'sk-test'
model    = 'some-model'

[diffs]

[[lsp]]
cmd = ['rust-analyzer']
filetypes = ['rs']
root_markers = ['Cargo.toml']
";
        let config: RediffConfig = toml::from_str(raw).expect("valid config");
        assert_eq!(config.diffs.max_tokens, None);
        assert_eq!(config.llm.api_type, ApiType::Anthropic);
        assert_eq!(config.llm.reasoning, Reasoning::XHigh);
    }

    #[test]
    fn no_lsp_defaults_to_off_and_can_be_set() {
        let base = r"
[llm]
api_type = 'openai'
base_url = 'https://example.com'
reasoning = 'medium'
api_key  = 'sk-test'
model    = 'some-model'

[diffs]

[[lsp]]
cmd = ['rust-analyzer']
filetypes = ['rs']
root_markers = ['Cargo.toml']
";
        let config: RediffConfig = toml::from_str(base).expect("valid config");
        assert!(!config.no_lsp, "absent means off");

        // Top-level keys must precede any table: splice it in ahead of `[llm]`.
        let raw = base.replace("[llm]", "no_lsp = true\n\n[llm]");
        let config: RediffConfig = toml::from_str(&raw).expect("no_lsp parses");
        assert!(config.no_lsp);

        // The cache key hashes the serialized config — the flag must show
        // up there, or LSP and --no-lsp runs would share entries.
        let serialized = toml::to_string(&config).expect("serializes");
        assert!(serialized.contains("no_lsp = true"), "{serialized}");
    }

    #[test]
    fn language_ids_default_to_empty_and_survive_a_round_trip() {
        let base = r"
[llm]
api_type = 'openai'
base_url = 'https://example.com/v1'
reasoning = 'medium'
api_key  = 'sk-test'
model    = 'some-model'

[diffs]

[[lsp]]
cmd = ['tofu-ls', 'serve']
filetypes = ['tf', 'tfvars', 'tofu']
root_markers = ['.terraform']
";
        // Absent ⇒ no didOpen mapping for the entry.
        let config: RediffConfig = toml::from_str(base).expect("valid config");
        assert!(config.lsp[0].language_ids.is_empty());

        // Set ⇒ parsed, and the serialization keeps it (the cache key
        // digests it) — deterministically ordered.
        let raw =
            format!("{base}language_ids = {{ tf = 'terraform', tfvars = 'terraform-vars' }}\n");
        let config: RediffConfig = toml::from_str(&raw).expect("language_ids parses");
        assert_eq!(config.lsp[0].language_ids["tf"], "terraform");
        assert_eq!(config.lsp[0].language_ids["tfvars"], "terraform-vars");

        let serialized = toml::to_string(&config).expect("serializes");
        assert!(serialized.contains("language_ids"), "{serialized}");
        let tf_pos = serialized.find("\"tf\"").expect("tf key");
        let tfvars_pos = serialized.find("\"tfvars\"").expect("tfvars key");
        assert!(tf_pos < tfvars_pos, "BTreeMap order: {serialized}");

        // Empty maps stay out of the serialization: entries that never
        // didOpen keep their exact cache-key shape.
        let plain: RediffConfig = toml::from_str(base).expect("valid config");
        let serialized = toml::to_string(&plain).expect("serializes");
        assert!(!serialized.contains("language_ids"), "{serialized}");
    }

    #[test]
    fn debug_output_redacts_the_api_key() {
        let config = LlmConfig {
            api_type: ApiType::OpenAi,
            base_url: "https://example.com".to_owned(),
            reasoning: Reasoning::Medium,
            api_key: SecretString::from("sk-secret"),
            model: "test-model".to_owned(),
        };
        let debug = format!("{config:?}");
        assert!(!debug.contains("sk-secret"), "{debug}");
        assert!(debug.contains("[REDACTED]"), "{debug}");
    }

    #[test]
    fn the_api_key_is_never_serialized() {
        let config = LlmConfig {
            api_type: ApiType::OpenAi,
            base_url: "https://example.com".to_owned(),
            reasoning: Reasoning::Medium,
            api_key: SecretString::from("sk-secret"),
            model: "test-model".to_owned(),
        };
        let serialized = toml::to_string(&config).expect("serializes");
        assert!(!serialized.contains("sk-secret"), "{serialized}");
    }
}
