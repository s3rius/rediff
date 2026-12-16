#![cfg_attr(coverage_nightly, feature(coverage_attribute))]

//! Core library for rediff — git diff → LSP structural analysis → LLM-driven chunk splitting.
//!
//! Roadmap in progress (PLAN.md §16): fetch, parsing, the token gate, file
//! routing, LSP structural analysis, the per-hunk summaries, the LLM pass
//! and chunk finalization are real.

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
