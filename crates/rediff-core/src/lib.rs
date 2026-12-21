pub mod config;
pub mod observer;

pub(crate) mod arranger;
pub(crate) mod error;
pub(crate) mod git;
pub(crate) mod llm;
pub(crate) mod lsp;
pub(crate) mod splitter;

pub use error::RediffError;
pub use lsp::{Definition, LSPClient};
pub use splitter::{SplitChunk, Splitter};
