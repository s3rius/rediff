pub mod config;
pub mod git;
pub mod github;
pub mod observer;

pub(crate) mod arranger;
pub(crate) mod error;
pub(crate) mod llm;
pub(crate) mod lsp;
pub(crate) mod splitter;

pub use error::{RediffError, RediffResult};
pub use lsp::{LSPClient, LspProcess, LspProcessConfig, definitions::Definition, hover::HoverDocs};
pub use splitter::{SplitChunk, Splitter};
// The LSP units the review page's go-to-definition queries name: a
// position, the range between two of them, and the URI a location
// arrives under — the worker passes them on.
pub use lsp_types::{Position, Range, Uri};
