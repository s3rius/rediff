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
//! Roadmap in progress (PLAN.md §16): the git fetch stage (diff + untracked
//! synthesis) is real; parsing, chunking and the rest of the pipeline land
//! with later steps.

mod config;
mod error;
mod git;
mod model;
mod split;

pub use config::{ApiType, DiffsConfig, LlmConfig, LspConfig, Reasoning, RediffConfig};
pub use error::RediffError;
pub use model::{DiffChunk, DiffSource};
pub use split::split_diffs;
