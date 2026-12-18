#![cfg_attr(coverage_nightly, feature(coverage_attribute))]

//! Core library for rediff — git diff → LSP structural analysis → LLM-driven chunk splitting.

mod analysis;
mod cache;
mod config;
mod error;
mod finalize;
mod gate;
mod git;
mod llm;
mod lsp;
mod model;
mod parse;
mod progress;
mod routing;
mod split;
mod summary;
#[cfg(test)]
mod testutil;

pub use analysis::{Analysis, Candidate, HunkRef, Link, TouchedSymbol};
pub use cache::DiskCache;
pub use config::{ApiType, LspConfig, Reasoning, RediffConfig};
pub use error::RediffError;
pub use git::{fetch_branch_diff, fetch_diff, fetch_diff_with_context, repo_root};
pub use llm::rig::RigClient;
pub use model::DiffChunk;
pub use parse::HunkSpan;
pub use progress::{NoopObserver, SplitEvent, SplitObserver, SplitStage};
pub use split::{Iteration, SplitHistory, SplitStore, Splitter};
