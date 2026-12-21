use std::collections::HashMap;

use secrecy::SecretString;

#[derive(Debug, Clone, PartialEq, Eq, serde::Deserialize, serde::Serialize)]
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
    pub temperature: Option<f64>
}

#[derive(Debug, Clone, serde::Deserialize)]
pub struct LSPConfig {
    pub cmd: Vec<String>,
    pub file_extensions: Vec<String>,
    pub root_markers: Vec<String>,
    pub language_ids: HashMap<String, String>,
}

#[derive(Debug, Clone, serde::Deserialize)]
pub struct RediffConfig {
    pub llm: LLMConfig,
    /// Language servers are optional: a config with only `[llm]`
    /// reviews without LSP enrichment, which degrades gracefully.
    #[serde(default)]
    pub lsp: HashMap<String, LSPConfig>,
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
        assert_eq!(rust.language_ids.get("rs").map(String::as_str), Some("rust"));
    }

    #[test]
    fn temperature_is_optional_and_antropic_spelling_is_accepted() {
        let config: RediffConfig =
            toml::from_str(&SAMPLE.replace("temperature = 0.2", "").replace("\"openai\"", "\"antropic\""))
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
}
