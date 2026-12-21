//! Slicing a chunk's diff by hunk for the Tests filter
//! ([`filter_hunks`]): the core's diffs already carry whole-file
//! context, so the viewer folds unchanged lines itself — there is
//! nothing left to synthesize.
//!
//! Pure text surgery on the git-diff shape; no git, no I/O.

/// One side's coverage: `(start, count)` — one-based line numbers and a
/// line count, exactly as the `@@` header carries them.
type Range = (usize, usize);

/// Splits a patch into its file sections: each begins at a `diff --git`
/// line — the section's key, verbatim — and runs to the next one (or to
/// the end). Text before the first header belongs to no section.
pub fn split_sections(patch: &str) -> Vec<(String, String)> {
    let mut sections: Vec<(String, String)> = Vec::new();
    let mut key: Option<String> = None;
    let mut body = String::new();
    for line in patch.lines() {
        if let Some(rest) = line.strip_prefix("diff --git ") {
            if let Some(previous) = key.take() {
                sections.push((previous, std::mem::take(&mut body)));
            }
            key = Some(rest.to_owned());
        }
        if key.is_some() {
            body.push_str(line);
            body.push('\n');
        }
    }
    if let Some(key) = key {
        sections.push((key, body));
    }
    sections
}

/// The chunk's diff with only the hunks whose id passes `keep`: the
/// Tests filter slices a chunk this way. Hunks align positionally with
/// `hunk_ids` — ascending, per the model's contract — so the kth `@@`
/// section carries hunk `hunk_ids[k]`. A file section that loses every
/// hunk disappears with it — but a section that never carried a hunk at
/// all (a binary difference, a mode change) has nothing for the filter
/// to decide about and rides verbatim. A diff whose hunk count does not
/// match `hunk_ids` passes through untouched: it is not the shape the
/// model promises, and slicing it would corrupt it.
pub fn filter_hunks(diff: &str, hunk_ids: &[u32], keep: impl Fn(u32) -> bool) -> String {
    let hunk_count = diff.lines().filter(|line| line.starts_with("@@ ")).count();
    if hunk_count != hunk_ids.len() {
        return diff.to_owned();
    }
    let mut next_id = 0;
    let mut out = String::new();
    for (_, section) in split_sections(diff) {
        // The section's header lines ride along only when the section
        // keeps a hunk; buffer them until then.
        let mut preamble = String::new();
        let mut body = String::new();
        let mut had_hunk = false;
        let mut lines = section.lines().peekable();
        while let Some(line) = lines.next() {
            if !line.starts_with("@@ ") {
                preamble.push_str(line);
                preamble.push('\n');
                continue;
            }
            had_hunk = true;
            // The count check above bounds this: one id per `@@`, in order.
            let id = hunk_ids[next_id];
            next_id += 1;
            let keep_hunk = keep(id);
            if keep_hunk {
                body.push_str(line);
                body.push('\n');
            }
            // The hunk body rides the header — kept or skipped together.
            // An empty line is an empty context line: it rides the hunk
            // like any other body line.
            while let Some(body_line) = lines.peek() {
                if !(body_line.is_empty() || body_line.starts_with([' ', '+', '-', '\\'])) {
                    break;
                }
                let body_line = *body_line;
                lines.next();
                if keep_hunk {
                    body.push_str(body_line);
                    body.push('\n');
                }
            }
        }
        if !had_hunk {
            // A section without a single hunk — a binary file's
            // difference note, a mode change — carries nothing the
            // filter can decide about: it rides verbatim instead of
            // disappearing with the emptied files.
            out.push_str(&preamble);
        } else if !body.is_empty() {
            out.push_str(&preamble);
            out.push_str(&body);
        }
    }
    out
}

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

#[cfg(test)]
mod tests {
    use super::*;
    use gpui_kit::component::diff::DiffFile;

    /// A two-file chunk diff: file a carries hunks 0 and 1 — the first a
    /// test change, the second production — file b carries hunk 2. The
    /// shape the Tests filter slices.
    fn two_file_chunk() -> String {
        let mut patch =
            String::from("diff --git a/a.txt b/a.txt\n--- a/a.txt\n+++ b/a.txt\n@@ -1,3 +1,3 @@\n");
        patch.push_str(" line 1\n-line 2\n+TWO\n line 3\n");
        patch.push_str("@@ -5,3 +5,3 @@\n line 5\n-line 6\n+SECOND\n line 7\n");
        patch.push_str("diff --git a/b.txt b/b.txt\n--- a/b.txt\n+++ b/b.txt\n@@ -1,3 +1,3 @@\n");
        patch.push_str(" line 1\n-line 2\n+PROD\n line 3\n");
        patch
    }

    #[test]
    fn a_filter_keeps_the_hunks_that_pass_and_drops_emptied_files() {
        let diff = two_file_chunk();
        let ids: [u32; 3] = [0, 1, 2];

        // Without: hunk 0 (a test) drops; file a survives on hunk 1 and
        // file b on hunk 2.
        let without = filter_hunks(&diff, &ids, |id| id != 0);
        assert!(without.contains("+SECOND\n"), "{without}");
        assert!(without.contains("+PROD\n"), "{without}");
        assert!(!without.contains("+TWO"), "{without}");
        let files = DiffFile::parse(&without).expect("the sliced patch parses");
        assert_eq!(files.len(), 2);

        // Only: hunk 0 stays; file b loses its only hunk and disappears.
        let only = filter_hunks(&diff, &ids, |id| id == 0);
        assert!(only.contains("+TWO\n"), "{only}");
        assert!(!only.contains("+SECOND"), "{only}");
        assert!(!only.contains("b.txt"), "{only}");
        let files = DiffFile::parse(&only).expect("the sliced patch parses");
        assert_eq!(files.len(), 1);
        assert_eq!(files[0].path().as_str(), "a.txt");

        // Nothing kept: nothing left.
        assert_eq!(filter_hunks(&diff, &ids, |_| false), "");

        // A hunk count that does not match the ids is not the shape the
        // model promises: the diff passes through untouched.
        assert_eq!(filter_hunks(&diff, &[0], |_| true), diff);
    }

    #[test]
    fn a_headerless_section_rides_the_filter_verbatim() {
        // The two-file chunk plus a binary file's section: no hunks at
        // all — nothing the Tests filter can decide about.
        let mut diff = two_file_chunk();
        diff.push_str("diff --git a/bin.dat b/bin.dat\n");
        diff.push_str("index 1234567..89abcde 100644\n");
        diff.push_str("Binary files a/bin.dat and b/bin.dat differ\n");
        let ids: [u32; 3] = [0, 1, 2];

        // Every hunk dropped: the text files disappear with theirs, the
        // binary note stays — it must not vanish with the filter.
        let out = filter_hunks(&diff, &ids, |_| false);
        assert!(
            out.contains("Binary files a/bin.dat and b/bin.dat differ"),
            "{out}"
        );
        assert!(out.contains("diff --git a/bin.dat b/bin.dat"), "{out}");
        assert!(!out.contains("a.txt"), "{out}");
        assert!(!out.contains("b.txt"), "{out}");

        // And with every hunk kept, the section rides in its place.
        let out = filter_hunks(&diff, &ids, |_| true);
        assert!(out.contains("+SECOND\n"), "{out}");
        assert!(out.contains("Binary files"), "{out}");
    }

}
