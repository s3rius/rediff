use rig::completion::StructuredOutputError;

pub type RediffResult<T> = Result<T, RediffError>;

#[derive(Debug, thiserror::Error)]
pub enum RediffError {
    #[error("Misconfigured LSP: {0}")]
    IncorrectLSPCommand(String),
    #[error("LSP error: {0}")]
    LSPError(String),
    /// A server answered a query with `ContentModified` (-32801): the
    /// document it was just told about is still settling, and the answer
    /// may come once it has. The client's settling loop retries on this.
    #[error("LSP server reports the document still settling: {0}")]
    LSPContentModified(String),
    #[error("LLM calling error: {0}")]
    RigError(#[from] Box<StructuredOutputError>),
    #[error("IO Error: {0}")]
    IOError(#[from] std::io::Error),
    #[error("Git error: {0}")]
    Git(String),
    #[error("GitHub error: {0}")]
    GitHub(String),
    #[error("cannot parse diff: {0}")]
    DiffParse(#[from] diffy::patch_set::PatchSetParseError),
    #[error("LLM grouping is invalid: {0}")]
    Rearrange(#[from] crate::arranger::RearrangeError),
}

// The StructuredOutput error is too large.
// So why not boxing it?
impl From<StructuredOutputError> for RediffError {
    fn from(err: StructuredOutputError) -> Self {
        Self::RigError(Box::new(err))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn io_errors_convert_and_keep_their_message() {
        let err = RediffError::from(std::io::Error::new(std::io::ErrorKind::NotFound, "gone"));
        assert!(matches!(err, RediffError::IOError(_)));
        assert!(err.to_string().contains("gone"), "{err}");
    }

    #[test]
    fn parse_and_simple_variants_render_their_messages() {
        let err = RediffError::from(crate::arranger::RearrangeError::Parse("bad @@".into()));
        assert!(matches!(err, RediffError::Rearrange(_)));
        assert_eq!(
            err.to_string(),
            "LLM grouping is invalid: cannot parse diff: bad @@"
        );
        assert_eq!(
            RediffError::LSPError("no server".into()).to_string(),
            "LSP error: no server"
        );
        assert_eq!(
            RediffError::Git("boom".into()).to_string(),
            "Git error: boom"
        );
        assert_eq!(
            RediffError::GitHub("boom".into()).to_string(),
            "GitHub error: boom"
        );
        assert_eq!(
            RediffError::IncorrectLSPCommand("empty cmd".into()).to_string(),
            "Misconfigured LSP: empty cmd"
        );
    }
}
