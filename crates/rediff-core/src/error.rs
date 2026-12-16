//! Error surface of the core.

/// Every failure mode the pipeline can produce.
#[derive(thiserror::Error, Debug)]
pub enum RediffError {
    #[error("git error: {0}")]
    Git(String),
    #[error("LSP error: {0}")]
    Lsp(String),
    #[error("LLM error: {0}")]
    Llm(String),
    #[error("parse error: {0}")]
    Parse(String),
    #[error("diff too large: ~{got} tokens exceeds max_tokens ({limit})")]
    TooLarge { got: usize, limit: usize },
    /// A session was asked for something its state cannot serve — a comment
    /// before any split or resume.
    #[error("session state error: {0}")]
    State(String),
}
