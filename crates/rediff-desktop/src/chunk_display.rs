//! Patch fixtures shared crate-wide by the review tests: the whole-file
//! display patch and the per-chunk patches. Pure test data — no git, no
//! I/O. The Tests filter's slicing lives in the core now (it renders the
//! filtered views at split time), so nothing here synthesizes a diff.

/// The patch fixtures, shared crate-wide: the whole-file display patch
/// and per-chunk patches. The review screen's
/// round-trip repro installs these through the real pipeline.
#[cfg(test)]
pub mod fixtures {
    use std::fmt::Write as _;
    /// A 200-line file, changed twice: line 10 becomes TEN (the hunk
    /// chunk A holds), line 100 becomes HUNDRED (the hunk chunk B
    /// holds). The display patch carries the whole file with both
    /// changes marked.
    pub fn display_patch() -> String {
        let mut patch = String::from(
            "diff --git a/f.txt b/f.txt\n--- a/f.txt\n+++ b/f.txt\n@@ -1,200 +1,200 @@\n",
        );
        for n in 1..=200 {
            match n {
                10 => patch.push_str("-line 10\n+TEN\n"),
                100 => patch.push_str("-line 100\n+HUNDRED\n"),
                _ => {
                    writeln!(patch, " line {n}").expect("writing into a String");
                }
            }
        }
        patch
    }

    /// A chunk diff carrying one hunk around `changed`, seven lines of
    /// context each side — the shape the review fetch produces.
    pub fn chunk_patch(changed: usize, marker: &str) -> String {
        let start = changed - 7;
        let header = format!(
            "diff --git a/f.txt b/f.txt\n--- a/f.txt\n+++ b/f.txt\n@@ -{start},15 +{start},15 @@\n"
        );
        let mut patch = header;
        for n in start..=changed + 7 {
            if n == changed {
                writeln!(patch, "-line {n}").expect("writing into a String");
                writeln!(patch, "+{marker}").expect("writing into a String");
            } else {
                writeln!(patch, " line {n}").expect("writing into a String");
            }
        }
        patch
    }
}
