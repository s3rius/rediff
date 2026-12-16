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

pub use config::{ApiType, RediffConfig};
pub use error::RediffError;
pub use git::{fetch_diff, repo_root};
pub use llm::rig::RigClient;
pub use model::DiffChunk;
pub use split::split_raw;
