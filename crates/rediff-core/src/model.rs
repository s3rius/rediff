//! Core data model.

use serde::{Deserialize, Serialize};

/// One reviewable chunk of the original diff.
///
/// The serde derives exist for the CLI's split-result cache, which stores
/// the chunks verbatim.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DiffChunk {
    pub title: String,
    /// Git-diff format — carries the file paths, so no separate `files` field.
    pub diff: String,
    /// The chunk's hunk ids, ascending — the order the hunks appear in
    /// `diff`. Aligns positionally with the diff's `@@` sections, so
    /// consumers can slice the diff by hunk.
    pub hunk_ids: Vec<usize>,
    /// The ids of this chunk's hunks the LLM classified as test changes.
    /// Hunks not listed here are production code.
    pub test_hunks: Vec<usize>,
}
