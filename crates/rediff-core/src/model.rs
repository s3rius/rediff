//! Core data model.

/// Where the diff to split comes from.
///
/// Single-variant enum on purpose (future-proofing, zero cost); range mode
/// (`<a>..<b>`) was deliberately dropped — LSP resolution needs the
/// post-change state on disk, i.e. the working tree.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DiffSource {
    /// `rediff <ref>` → `git diff <ref>`: working tree vs `<ref>`,
    /// bundling committed + staged + unstaged changes.
    Ref(String),
}

/// One reviewable chunk of the original diff.
#[derive(Debug, Clone, PartialEq, Eq)]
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
