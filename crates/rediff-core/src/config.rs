use std::collections::HashMap;

use secrecy::SecretString;

#[derive(Debug, Clone, serde::Deserialize)]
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
    pub lsp: HashMap<String, LSPConfig>,
}
