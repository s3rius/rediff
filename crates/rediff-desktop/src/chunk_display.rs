//! The per-chunk display patch (§6.4): the review's display diff carries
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

use std::fmt::Write as _;

/// One side's coverage: `(start, count)` — one-based line numbers and a
/// line count, exactly as the `@@` header carries them.
type Range = (usize, usize);

/// Rewrites `chunk_diff`'s view of `display_patch`: every file the chunk
/// carries comes back whole, with only the chunk's own hunks marked.
pub fn synthesize(display_patch: &str, chunk_diff: &str) -> String {
    let display = split_sections(display_patch);
    let mut out = String::new();
    for (key, section) in split_sections(chunk_diff) {
        let display_section = display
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
fn split_sections(patch: &str) -> Vec<(String, String)> {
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
        if !line.starts_with([' ', '+', '-', '\\']) {
            break;
        }
        let line = lines.next().expect("peeked a line");
        match line.chars().next() {
            Some(' ') => {
                body.push(line.to_owned());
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
    writeln!(out, "@@ -{old_start},{kept_original} +{new_start},{kept_modified} @@")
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

#[cfg(test)]
mod tests {
    use super::*;
    use gpui_kit::component::diff::DiffFile;

    /// A 200-line file, changed twice: line 10 becomes TEN (the hunk
    /// chunk A holds), line 100 becomes HUNDRED (the hunk chunk B
    /// holds). The display patch carries the whole file with both
    /// changes marked.
    fn display_patch() -> String {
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
    fn chunk_patch(changed: usize, marker: &str) -> String {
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
}