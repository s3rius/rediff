//! Review modes over the cached stack: tests ride with their functionality
//! in the split (the LLM decides — PLAN §9), and the markers let the review
//! loop show the changes **with**, **without**, or **only** the tests. The
//! split runs once; the modes are a lens over it.
//!
//! Slicing a chunk's diff by hunk works positionally: `DiffChunk.hunk_ids`
//! is ascending and matches the order of the diff's `@@` sections, so the
//! keep-bits align one-to-one. File sections left without a kept hunk drop
//! out entirely — a header without hunks is noise, and a patch section
//! without hunks is one `git apply` would choke on.

use rediff_core::DiffChunk;

/// How the review loop treats test hunks.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TestsMode {
    /// Everything — the default view.
    With,
    /// Production changes only.
    Without,
    /// Test changes only.
    Only,
}

impl TestsMode {
    /// The cycle: with → without → only → with.
    pub const fn next(self) -> Self {
        match self {
            Self::With => Self::Without,
            Self::Without => Self::Only,
            Self::Only => Self::With,
        }
    }

    /// The mode's name, for the picker's title.
    pub const fn label(self) -> &'static str {
        match self {
            Self::With => "with",
            Self::Without => "without",
            Self::Only => "only",
        }
    }
}

/// One chunk as the reviewer sees it under a mode.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ViewChunk {
    pub title: String,
    pub diff: String,
}

/// The stack through the lens of `mode`: chunks whose hunks are all
/// filtered out drop off the list entirely.
pub fn apply(chunks: &[DiffChunk], mode: TestsMode) -> Vec<ViewChunk> {
    match mode {
        TestsMode::With => chunks
            .iter()
            .map(|chunk| ViewChunk {
                title: chunk.title.clone(),
                diff: chunk.diff.clone(),
            })
            .collect(),
        TestsMode::Without => filtered(chunks, false),
        TestsMode::Only => filtered(chunks, true),
    }
}

/// Keep the hunks matching `want_test` (or every hunk of a chunk that
/// carries no markers at all — the mechanical chunk stays intact in
/// `Without` mode).
fn filtered(chunks: &[DiffChunk], want_test: bool) -> Vec<ViewChunk> {
    let mut views = Vec::new();
    for chunk in chunks {
        if chunk.hunk_ids.is_empty() {
            // Mechanical content: no ids, no markers — it survives `Without`
            // untouched and vanishes from `Only` (no test hunks to show).
            if !want_test {
                views.push(ViewChunk {
                    title: chunk.title.clone(),
                    diff: chunk.diff.clone(),
                });
            }
            continue;
        }

        let keep: Vec<bool> = chunk
            .hunk_ids
            .iter()
            .map(|id| chunk.test_hunks.contains(id) == want_test)
            .collect();
        if !keep.iter().any(|kept| *kept) {
            continue; // Nothing of this chunk survives the mode.
        }

        // The keep-bits align with the diff's `@@` sections only when the
        // id list matches the text; a mismatch means the chunk is not
        // sliceable — show it whole rather than wrong.
        let text_hunks = chunk
            .diff
            .lines()
            .filter(|line| line.starts_with("@@"))
            .count();
        let diff = if text_hunks == chunk.hunk_ids.len() {
            slice_diff(&chunk.diff, &keep)
        } else {
            tracing::warn!(
                "chunk {:?}: {} ids but {} diff hunks — showing it unfiltered",
                chunk.title,
                chunk.hunk_ids.len(),
                text_hunks
            );
            chunk.diff.clone()
        };
        views.push(ViewChunk {
            title: chunk.title.clone(),
            diff,
        });
    }
    views
}

/// The diff text with the hunks marked in `keep` removed; file sections
/// left without a kept hunk drop out. `keep` aligns with the text's `@@`
/// sections in order.
fn slice_diff(diff: &str, keep: &[bool]) -> String {
    let mut out = String::new();
    let mut keep_iter = keep.iter().copied();
    for section in parse_sections(diff) {
        let kept: Vec<&Vec<String>> = section
            .hunks
            .iter()
            .filter(|_| keep_iter.next().unwrap_or(true))
            .collect();
        // A section with no hunks at all carries non-hunk content (mechanical
        // leftovers); it survives whenever the chunk does.
        if section.hunks.is_empty() || !kept.is_empty() {
            for line in &section.header {
                out.push_str(line);
                out.push('\n');
            }
            for hunk in kept {
                for line in hunk {
                    out.push_str(line);
                    out.push('\n');
                }
            }
        }
    }
    out
}

/// One `diff --git` section: the lines before its first hunk (headers, mode
/// lines, binary markers) and its hunks (each hunk's full lines).
#[derive(Default)]
struct Section {
    header: Vec<String>,
    hunks: Vec<Vec<String>>,
}

fn parse_sections(diff: &str) -> Vec<Section> {
    let mut sections: Vec<Section> = Vec::new();
    let mut current = Section {
        header: Vec::new(),
        hunks: Vec::new(),
    };
    let mut in_hunk = false;
    for line in diff.lines() {
        if line.starts_with("diff --git ") && (!current.header.is_empty() || in_hunk) {
            sections.push(std::mem::take(&mut current));
            in_hunk = false;
        }
        if line.starts_with("@@") {
            in_hunk = true;
            current.hunks.push(Vec::new());
        }
        if in_hunk {
            // The just-pushed hunk is the only one that can be missing.
            current
                .hunks
                .last_mut()
                .expect("hunk open")
                .push(line.to_owned());
        } else {
            current.header.push(line.to_owned());
        }
    }
    sections.push(current);
    sections
}

#[cfg(test)]
mod tests {
    use super::*;

    fn chunk(title: &str, diff: &str, hunk_ids: Vec<usize>, test_hunks: Vec<usize>) -> DiffChunk {
        DiffChunk {
            title: title.to_owned(),
            diff: diff.to_owned(),
            hunk_ids,
            test_hunks,
        }
    }

    /// A two-file chunk: `src/a.rs` carries hunks 0 (production) and 1
    /// (test); `src/b.rs` carries hunk 2 (production).
    const TWO_FILES: &str = "\
diff --git a/src/a.rs b/src/a.rs
--- a/src/a.rs
+++ b/src/a.rs
@@ -1 +1 @@
-a0
+b0
@@ -2 +2 @@
-a1
+b1
diff --git a/src/b.rs b/src/b.rs
--- a/src/b.rs
+++ b/src/b.rs
@@ -3 +3 @@
-a2
+b2
";

    #[test]
    fn with_tests_shows_everything_unchanged() {
        let chunks = vec![chunk("All", TWO_FILES, vec![0, 1, 2], vec![1])];
        let views = apply(&chunks, TestsMode::With);
        assert_eq!(views.len(), 1);
        assert_eq!(views[0].diff, TWO_FILES);
    }

    #[test]
    fn without_tests_drops_test_hunks_and_their_files() {
        // Hunk 1 is the test: `src/a.rs` keeps hunk 0, `src/b.rs` stays.
        let chunks = vec![chunk("Mixed", TWO_FILES, vec![0, 1, 2], vec![1])];
        let views = apply(&chunks, TestsMode::Without);

        assert_eq!(views.len(), 1);
        assert_eq!(
            views[0].diff,
            "\
diff --git a/src/a.rs b/src/a.rs
--- a/src/a.rs
+++ b/src/a.rs
@@ -1 +1 @@
-a0
+b0
diff --git a/src/b.rs b/src/b.rs
--- a/src/b.rs
+++ b/src/b.rs
@@ -3 +3 @@
-a2
+b2
"
        );
    }

    #[test]
    fn only_tests_keeps_test_hunks_and_drops_the_rest() {
        let chunks = vec![chunk("Mixed", TWO_FILES, vec![0, 1, 2], vec![1])];
        let views = apply(&chunks, TestsMode::Only);

        assert_eq!(views.len(), 1);
        assert_eq!(
            views[0].diff,
            "\
diff --git a/src/a.rs b/src/a.rs
--- a/src/a.rs
+++ b/src/a.rs
@@ -2 +2 @@
-a1
+b1
"
        );
    }

    #[test]
    fn chunks_fully_filtered_out_vanish() {
        let prod = chunk("Prod", TWO_FILES, vec![0, 2], Vec::new());
        let tests = chunk("Tests", TWO_FILES, vec![1], vec![1]);

        assert_eq!(
            apply(&[prod.clone(), tests.clone()], TestsMode::Without).len(),
            1
        );
        assert_eq!(
            apply(&[prod, tests], TestsMode::Only)[0].title,
            "Tests",
            "only the test chunk survives"
        );
    }

    #[test]
    fn the_mechanical_chunk_survives_without_and_dies_in_only() {
        let mechanical = chunk("Non-code changes", "header-only\n", Vec::new(), Vec::new());

        let without = apply(std::slice::from_ref(&mechanical), TestsMode::Without);
        assert_eq!(without.len(), 1, "no test hunks — everything stays");
        assert_eq!(without[0].diff, "header-only\n");

        assert_eq!(
            apply(std::slice::from_ref(&mechanical), TestsMode::Only),
            Vec::<ViewChunk>::new()
        );
    }

    #[test]
    fn a_mismatched_id_list_shows_the_chunk_whole() {
        // Two ids, three `@@` sections: not sliceable — show it rather than
        // slice it wrong.
        let chunk = chunk(
            "Odd",
            &TWO_FILES.replace("@@ -2 +2 @@", "@@ -2 +2 @@\n@@ -9 +9 @@"),
            vec![0, 1],
            vec![1],
        );
        let views = apply(&[chunk], TestsMode::Without);
        assert_eq!(views.len(), 1);
        assert!(views[0].diff.contains("@@ -9 +9 @@"));
    }

    #[test]
    fn the_mode_cycle_loops() {
        assert_eq!(TestsMode::With.next(), TestsMode::Without);
        assert_eq!(TestsMode::Without.next(), TestsMode::Only);
        assert_eq!(TestsMode::Only.next(), TestsMode::With);
    }
}
