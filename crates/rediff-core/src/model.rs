//! Core data model (PLAN.md §5).

/// Where the diff to split comes from.
///
/// Single-variant enum on purpose (future-proofing, zero cost); range mode
/// (`<a>..<b>`) was deliberately dropped — it violates the working-tree /
/// LSP-position invariant (§2, §4).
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
}