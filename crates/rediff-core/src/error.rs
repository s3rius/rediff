use rig::completion::StructuredOutputError;

pub type RediffResult<T> = Result<T, RediffError>;

#[derive(Debug, thiserror::Error)]
pub enum RediffError {
    #[error("Misconfigured LSP: {0}")]
    IncorrectLSPCommand(String),
    #[error("LSP error: {0}")]
    LSPError(String),
    #[error("LSP bridge error: {0}")]
    LSPBridge(#[from] lsp_bridge::error::LspBridgeError),
    #[error("LLM calling error: {0}")]
    RigError(#[from] Box<StructuredOutputError>),
    #[error("IO Error: {0}")]
    IOError(#[from] std::io::Error),
    #[error("Git error: {0}")]
    Git(String),
    #[error("cannot parse diff: {0}")]
    DiffParse(#[from] diffy::patch_set::PatchSetParseError),
    #[error("LLM grouping is invalid: {0}")]
    Rearrange(#[from] crate::arranger::RearrangeError),
}

// The StructuredOutput error is too large.
// So why not boxing it?
impl From<StructuredOutputError> for RediffError {
    fn from(err: StructuredOutputError) -> Self {
        RediffError::RigError(Box::new(err))
    }
}
