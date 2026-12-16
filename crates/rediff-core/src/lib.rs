#![cfg_attr(coverage_nightly, feature(coverage_attribute))]
#![allow(unexpected_cfgs)]
#![warn(
    // Base lints.
    clippy::all,
    // Some pedantic lints.
    clippy::pedantic,
    // New lints which are cool.
    clippy::nursery,
)]
#![
    allow(
        // I don't care about this.
        clippy::module_name_repetitions,
        // Yo, the hell you should put
        // it in docs, if signature is clear as sky.
        clippy::missing_errors_doc
    )
]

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

pub use config::{ApiType, DiffsConfig, LlmConfig, LspConfig, Reasoning, RediffConfig};
pub use error::RediffError;
pub use git::fetch_diff;
pub use model::{DiffChunk, DiffSource};
pub use split::split_diffs;
