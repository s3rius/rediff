//! The per-chunk display patch: the review's display diff carries
//! every file whole — far beyond the default context, so each hunk spans
//! its file and the viewer's fold disclosures can reveal an entire file.
//! A whole-file patch marks every change of the file, though: two chunks
//! holding different hunks of one file would render identically.
//!
//! This module rewrites each chunk's view of the display patch: the
//! chunk's own hunks keep their marks; everything else in the file falls
//! back to base content — a `-` line outside a covered range becomes
//! context, a `+` line outside is dropped. The result is the file as
//! this chunk leaves it: the original side stays the base, the modified
//! side carries only this chunk's changes, and every line of the file is
//! present for the disclosures to step through.
//!
//! Pure text surgery on the git-diff shape both patches share; no git,
//! no I/O. A file the display patch does not carry passes through the
//! chunk's own text untouched.
//!
//! The module also slices a chunk's own diff by hunk for the Tests
//! filter ([`filter_hunks`]).

use std::fmt::Write as _;

/// One side's coverage: `(start, count)` — one-based line numbers and a
/// line count, exactly as the `@@` header carries them.
type Range = (usize, usize);

/// [`synthesize_over`] over a display patch split on the spot: the
/// one-shot convenience the tests use — a review splits its display
/// patch once and synthesizes every chunk's view over the shared
/// sections instead.
#[cfg(test)]
pub fn synthesize(display_patch: &str, chunk_diff: &str) -> String {
    synthesize_over(&split_sections(display_patch), chunk_diff)
}

/// Rewrites `chunk_diff`'s view of a display patch already split into
/// its file sections: every file the chunk carries comes back whole,
/// with only the chunk's own hunks marked. A review splits the
/// (potentially large) display patch once and synthesizes every
/// chunk's view over the shared sections instead of re-splitting per
/// chunk.
pub fn synthesize_over(display_sections: &[(String, String)], chunk_diff: &str) -> String {
    let mut out = String::new();
    for (key, section) in split_sections(chunk_diff) {
        let display_section = display_sections
            .iter()
            .find(|(display_key, _)| **display_key == key)
            .map(|(_, text)| text);
        match display_section {
            Some(display_section) => {
                let ranges = chunk_ranges(&section);
                out.push_str(&rewrite(&ranges, display_section));
            }
            // The display patch does not carry the file (a failed fetch,
            // a drifted header): the chunk's own text stands in.
            None => out.push_str(&section),
        }
    }
    out
}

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

/// The line ranges the chunk's hunks cover, parsed from its `@@`
/// headers — one `(original, modified)` pair per hunk, in patch order.
fn chunk_ranges(section: &str) -> Vec<(Range, Range)> {
    section
        .lines()
        .filter_map(|line| line.strip_prefix("@@ "))
        .filter_map(|rest| {
            let mut tokens = rest.split_whitespace();
            match (tokens.next(), tokens.next()) {
                (Some(old), Some(new)) => Some((parse_side(old), parse_side(new))),
                _ => None,
            }
        })
        .collect()
}

/// One `@@` side — `-a,b` or `+c,d`, the count omitted when one — as
/// `(start, count)`. A token that does not parse stands for line one of
/// one, covering as little as possible.
fn parse_side(token: &str) -> Range {
    let body = token.get(1..).unwrap_or_default();
    let mut parts = body.split(',');
    let start = parts.next().and_then(|part| part.parse().ok()).unwrap_or(1);
    let count = parts.next().and_then(|part| part.parse().ok()).unwrap_or(1);
    (start, count)
}

/// One file's display section rewritten to the chunk's view. Headers
/// pass through verbatim; each hunk keeps its `@@` start lines and its
/// body is walked with original and modified positions, marks kept or
/// fallen back per [`covers`]; the counts are recomputed over the
/// rewritten body.
fn rewrite(ranges: &[(Range, Range)], section: &str) -> String {
    let original: Vec<Range> = ranges.iter().map(|(old, _)| *old).collect();
    let modified: Vec<Range> = ranges.iter().map(|(_, new)| *new).collect();
    let mut out = String::new();
    let mut lines = section.lines().peekable();
    while let Some(line) = lines.next() {
        if line.starts_with("@@ ") {
            rewrite_hunk(&mut out, &mut lines, line, &original, &modified);
        } else {
            out.push_str(line);
            out.push('\n');
        }
    }
    out
}

/// One hunk of the display section: walk its body from the header's
/// start positions, rewriting every line outside the chunk's ranges —
/// a `-` line becomes context, a `+` line is dropped — and write the
/// hunk back with its counts recomputed.
fn rewrite_hunk(
    out: &mut String,
    lines: &mut std::iter::Peekable<std::str::Lines<'_>>,
    header: &str,
    original: &[Range],
    modified: &[Range],
) {
    let mut tokens = header
        .strip_prefix("@@ ")
        .unwrap_or_default()
        .split_whitespace();
    let (old_start, _) = tokens.next().map_or((1, 1), parse_side);
    let (new_start, _) = tokens.next().map_or((1, 1), parse_side);
    let mut body: Vec<String> = Vec::new();
    let mut original_line = old_start;
    let mut modified_line = new_start;
    // Whether the last body line was dropped: a "\ No newline" marker
    // describes the line before it and must go the same way.
    let mut last_dropped = false;
    while let Some(line) = lines.peek().copied() {
        // An empty line is an empty context line — emitters vary on
        // whether the space prefix survives; breaking here instead
        // would leak the rest of the hunk into the file body.
        if !(line.is_empty() || line.starts_with([' ', '+', '-', '\\'])) {
            break;
        }
        let line = lines.next().expect("peeked a line");
        match line.chars().next() {
            // Context — an empty line included: it stands on both sides,
            // written back in the canonical space-prefixed form so the
            // recomputed counts see it.
            None | Some(' ') => {
                body.push(if line.is_empty() {
                    ' '.to_string()
                } else {
                    line.to_owned()
                });
                last_dropped = false;
                original_line += 1;
                modified_line += 1;
            }
            Some('-') => {
                if covers(original, original_line) {
                    body.push(line.to_owned());
                } else {
                    // A change outside this chunk: its base line stands
                    // as context.
                    body.push(format!(" {}", &line[1..]));
                }
                last_dropped = false;
                original_line += 1;
            }
            Some('+') => {
                if covers(modified, modified_line) {
                    body.push(line.to_owned());
                    last_dropped = false;
                } else {
                    // Dropped otherwise: a change outside this chunk never
                    // happened in the file this chunk leaves behind.
                    last_dropped = true;
                }
                modified_line += 1;
            }
            // "\ No newline at end of file" rides the line before it —
            // kept only while that line was kept.
            _ => {
                if !last_dropped {
                    body.push(line.to_owned());
                }
            }
        }
    }
    let kept_original = body
        .iter()
        .filter(|line| line.starts_with([' ', '-']))
        .count();
    let kept_modified = body
        .iter()
        .filter(|line| line.starts_with([' ', '+']))
        .count();
    writeln!(
        out,
        "@@ -{old_start},{kept_original} +{new_start},{kept_modified} @@"
    )
    .expect("writing into a String");
    for line in &body {
        out.push_str(line);
        out.push('\n');
    }
}

/// Whether `line` (one-based) falls inside any covered range.
fn covers(ranges: &[Range], line: usize) -> bool {
    ranges
        .iter()
        .any(|&(start, count)| start <= line && line < start.saturating_add(count))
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
pub fn filter_hunks(diff: &str, hunk_ids: &[usize], keep: impl Fn(usize) -> bool) -> String {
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
/// and the per-chunk patches synthesized over it. The review screen's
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
    use crate::chunk_display::fixtures::{chunk_patch, display_patch};
    use gpui_kit::component::diff::DiffFile;

    fn texts(file: &DiffFile) -> Vec<String> {
        file.source_lines()
            .map(|(_, text)| text.to_string())
            .collect()
    }

    #[test]
    fn a_chunk_marks_only_its_own_hunks_over_the_whole_file() {
        let display = display_patch();

        // Chunk A's view: its change marked, the whole file present, and
        // chunk B's change fallen back to base content — the base line
        // stands as context, the new line is dropped.
        let synth_a = synthesize(&display, &chunk_patch(10, "TEN"));
        assert!(synth_a.contains("+TEN\n"), "{synth_a}");
        assert!(synth_a.contains("-line 10\n"), "{synth_a}");
        assert!(synth_a.contains(" line 100\n"), "{synth_a}");
        assert!(!synth_a.contains("-line 100\n"), "{synth_a}");
        assert!(!synth_a.contains("+HUNDRED"), "{synth_a}");
        let files = DiffFile::parse(&synth_a).expect("the synthesized patch parses");
        assert_eq!(files.len(), 1);
        let lines = texts(&files[0]);
        assert!(lines.contains(&"line 1".to_owned()), "{lines:?}");
        assert!(lines.contains(&"line 200".to_owned()), "{lines:?}");
        assert!(lines.contains(&"TEN".to_owned()), "{lines:?}");
        assert_eq!(files[0].additions(), 1);
        assert_eq!(files[0].deletions(), 1);

        // Chunk B's view: the symmetric one.
        let synth_b = synthesize(&display, &chunk_patch(100, "HUNDRED"));
        assert!(synth_b.contains("+HUNDRED\n"), "{synth_b}");
        assert!(synth_b.contains("-line 100\n"), "{synth_b}");
        assert!(!synth_b.contains("+TEN"), "{synth_b}");
        assert!(!synth_b.contains("-line 10\n"), "{synth_b}");
        let files = DiffFile::parse(&synth_b).expect("the synthesized patch parses");
        assert_eq!(files[0].additions(), 1);
        assert_eq!(files[0].deletions(), 1);
    }

    #[test]
    fn a_chunk_holding_both_hunks_marks_both() {
        let display = display_patch();
        let header = "diff --git a/f.txt b/f.txt\n--- a/f.txt\n+++ b/f.txt\n";
        let chunk_a = chunk_patch(10, "TEN");
        let chunk_b = chunk_patch(100, "HUNDRED");
        // One chunk owning both hunks: the second's text, headerless.
        let both = format!("{chunk_a}{}", &chunk_b[header.len()..]);

        let synth = synthesize(&display, &both);
        let files = DiffFile::parse(&synth).expect("the synthesized patch parses");
        assert_eq!(files[0].additions(), 2);
        assert_eq!(files[0].deletions(), 2);
        let lines = texts(&files[0]);
        assert!(lines.contains(&"TEN".to_owned()), "{lines:?}");
        assert!(lines.contains(&"HUNDRED".to_owned()), "{lines:?}");
    }

    #[test]
    fn a_file_the_display_patch_lacks_passes_through() {
        let chunk = chunk_patch(10, "TEN");
        assert_eq!(synthesize("", &chunk), chunk);
    }

    #[test]
    fn a_no_newline_marker_rides_its_line_in_or_out() {
        // A 40-line file whose last line is changed without a trailing
        // newline: the display patch carries the marker on both sides.
        let mut display = String::from(
            "diff --git a/f.txt b/f.txt\n--- a/f.txt\n+++ b/f.txt\n@@ -1,40 +1,40 @@\n",
        );
        for n in 1..=40 {
            match n {
                3 => {
                    writeln!(display, "-line 3").expect("writing into a String");
                    writeln!(display, "+THREE").expect("writing into a String");
                }
                40 => {
                    writeln!(display, "-line 40").expect("writing into a String");
                    display.push_str("\\ No newline at end of file\n");
                    writeln!(display, "+FORTY").expect("writing into a String");
                    display.push_str("\\ No newline at end of file\n");
                }
                _ => {
                    writeln!(display, " line {n}").expect("writing into a String");
                }
            }
        }

        // Chunk A holds the line-3 change; the EOF change is another
        // chunk's. Its view drops the FORTY line — and the marker that
        // described it — while the demoted line 40 keeps its own.
        let mut chunk_a = String::from(
            "diff --git a/f.txt b/f.txt\n--- a/f.txt\n+++ b/f.txt\n@@ -1,10 +1,10 @@\n",
        );
        for n in 1..=10 {
            if n == 3 {
                writeln!(chunk_a, "-line 3").expect("writing into a String");
                writeln!(chunk_a, "+THREE").expect("writing into a String");
            } else {
                writeln!(chunk_a, " line {n}").expect("writing into a String");
            }
        }
        let synth = synthesize(&display, &chunk_a);
        assert!(synth.contains("+THREE\n"), "{synth}");
        assert!(!synth.contains("+FORTY"), "{synth}");
        assert_eq!(synth.matches("\\ No newline").count(), 1, "{synth}");
        let files = DiffFile::parse(&synth).expect("the synthesized patch parses");
        assert_eq!(files[0].additions(), 1);
        assert_eq!(files[0].deletions(), 1);

        // Chunk B holds the EOF change: the symmetric view keeps both
        // markers — its own change's and the demoted line's — and drops
        // THREE's line.
        let mut chunk_b = String::from(
            "diff --git a/f.txt b/f.txt\n--- a/f.txt\n+++ b/f.txt\n@@ -31,10 +31,10 @@\n",
        );
        for n in 31..=39 {
            writeln!(chunk_b, " line {n}").expect("writing into a String");
        }
        writeln!(chunk_b, "-line 40").expect("writing into a String");
        chunk_b.push_str("\\ No newline at end of file\n");
        writeln!(chunk_b, "+FORTY").expect("writing into a String");
        chunk_b.push_str("\\ No newline at end of file\n");
        let synth = synthesize(&display, &chunk_b);
        assert!(synth.contains("+FORTY\n"), "{synth}");
        assert!(!synth.contains("+THREE"), "{synth}");
        assert_eq!(synth.matches("\\ No newline").count(), 2, "{synth}");
        let files = DiffFile::parse(&synth).expect("the synthesized patch parses");
        assert_eq!(files[0].additions(), 1);
        assert_eq!(files[0].deletions(), 1);
    }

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
        let ids = [0, 1, 2];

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
        let ids = [0, 1, 2];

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

    #[test]
    fn an_empty_context_line_rides_the_rewrite() {
        // A display hunk carrying an empty context line — emitters vary
        // on whether the space prefix survives. The rewrite must walk
        // past it, not break the hunk there and leak the rest into the
        // file body.
        let display = "diff --git a/f.txt b/f.txt\n--- a/f.txt\n+++ b/f.txt\n@@ -1,4 +1,4 @@\n a\n\n-b\n+B\n c\n";
        // A chunk whose ranges sit far below: nothing of the display's
        // change is this chunk's — every mark falls back.
        let chunk = "diff --git a/f.txt b/f.txt\n--- a/f.txt\n+++ b/f.txt\n@@ -100,1 +100,1 @@\n x\n-y\n+Y\n";

        let synth = synthesize(display, chunk);
        // The hunk survived whole: the empty line stands as context (in
        // the canonical space-prefixed form), the out-of-chunk change
        // fell back to context, the +B line is gone.
        assert!(synth.contains(" a\n \n b\n c\n"), "{synth}");
        assert!(!synth.contains("+B"), "{synth}");
        // The counts recount over the rewritten body: four context
        // lines on each side.
        assert!(synth.contains("@@ -1,4 +1,4 @@"), "{synth}");
        let files = DiffFile::parse(&synth).expect("the synthesized patch parses");
        assert_eq!(files[0].additions(), 0);
        assert_eq!(files[0].deletions(), 0);
    }

    #[test]
    fn a_filtered_view_marks_only_its_hunks_over_the_whole_file() {
        // The Tests filter slices a chunk, then the display synthesis
        // runs over the slice — the worker's pipeline per filter state.
        let display = display_patch();
        let header = "diff --git a/f.txt b/f.txt\n--- a/f.txt\n+++ b/f.txt\n";
        let chunk = format!(
            "{}{}",
            chunk_patch(10, "TEN"),
            &chunk_patch(100, "HUNDRED")[header.len()..]
        );
        let ids = [0, 1];

        // Production hunks only: TEN marked over the whole file, the
        // HUNDRED change fallen back to base content.
        let production = filter_hunks(&chunk, &ids, |id| id != 1);
        let view = synthesize(&display, &production);
        assert!(view.contains("+TEN\n"), "{view}");
        assert!(view.contains("-line 10\n"), "{view}");
        assert!(view.contains(" line 100\n"), "{view}");
        assert!(!view.contains("+HUNDRED"), "{view}");
        let files = DiffFile::parse(&view).expect("the synthesized patch parses");
        assert_eq!(files.len(), 1);
        assert_eq!(files[0].additions(), 1);
        assert_eq!(files[0].deletions(), 1);

        // Test hunks only: the symmetric view.
        let tests = filter_hunks(&chunk, &ids, |id| id == 1);
        let view = synthesize(&display, &tests);
        assert!(view.contains("+HUNDRED\n"), "{view}");
        assert!(view.contains("-line 100\n"), "{view}");
        assert!(!view.contains("+TEN"), "{view}");
        let files = DiffFile::parse(&view).expect("the synthesized patch parses");
        assert_eq!(files[0].additions(), 1);
        assert_eq!(files[0].deletions(), 1);
    }
}
