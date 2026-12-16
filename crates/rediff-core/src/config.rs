//! Configuration types (PLAN.md §6).
//!
//! The core never reads config from disk — the frontend (CLI) populates
//! [`RediffConfig`] and passes it in. The derives only lock the TOML
//! shape (`snake_case` keys, `openai`/`anthropic`, `low`…`xhigh`);
//! `Serialize` mirrors `Deserialize` so the frontend can fold the whole
//! config into its cache keys.

use serde::{Deserialize, Serialize};

/// Everything the core needs to split a diff.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
pub struct RediffConfig {
    pub llm: LlmConfig,
    pub diffs: DiffsConfig,
    pub lsp: Vec<LspConfig>,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
pub struct LlmConfig {
    pub api_type: ApiType,
    pub base_url: String,
    pub reasoning: Reasoning,
    pub api_key: String,
    pub model: String,
}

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
    /// Absent ⇒ unlimited (§6 decision 1; TOML has no `null`).
    pub max_tokens: Option<usize>,
}

/// One language server entry; Neovim-style `[[lsp]]` array of tables.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
pub struct LspConfig {
    /// Program + args (a list, not a string — §6 decision 3).
    pub cmd: Vec<String>,
    pub filetypes: Vec<String>,
    pub root_markers: Vec<String>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_the_plan_example_config() {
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
        let config: RediffConfig = toml::from_str(raw).expect("config matches the locked TOML shape");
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
}