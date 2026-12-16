#![cfg_attr(coverage_nightly, feature(coverage_attribute))]

//! Core library for rediff — git diff → LSP structural analysis → LLM-driven chunk splitting.

mod analysis;
mod config;
mod error;
mod finalize;
mod gate;
mod git;
mod llm;
mod lsp;
mod model;
mod parse;
mod routing;
mod split;
mod summary;
#[cfg(test)]
mod testutil;

pub use config::{ApiType, DiffsConfig, LlmConfig, LspConfig, Reasoning, RediffConfig};
pub use error::RediffError;
pub use git::fetch_diff;
pub use llm::rig::RigClient;
pub use llm::{LlmChunking, LlmClient, LlmError};
pub use model::{DiffChunk, DiffSource};
pub use split::{split_diffs, split_raw};
