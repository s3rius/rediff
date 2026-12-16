//! Diff parsing.
//!
//! [`parse_diff`] turns the raw git diff from the git module into a structured
//! [`ParsedDiff`]: per-file operations, hunks with line ranges, and owned line
//! content — built on diffy's git-aware `patch_set` parser.
//!
//! A lightweight line scanner slices the input into verbatim sections first
//! (file headers and hunk texts): diffy doesn't expose source offsets, and
//! chunk reconstruction (`git apply -R` on copies, difft) needs byte-exact
//! diff text. So structure comes from diffy, raw text from the scanner, and
//! the two views are zipped per section — each `diff --git` boundary yields
//! exactly one [`ParsedFile`].

use std::path::{Component, Path};

use diffy::Line;
use diffy::patch_set::{FileOperation, FilePatch, ParseOptions, PatchKind, PatchSet};

use crate::error::RediffError;

/// A parsed git diff: the files it touches, in diff order.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParsedDiff {
    pub files: Vec<ParsedFile>,
}

/// One file's entry in the diff.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParsedFile {
    /// True when git removed the whole file (`+++ /dev/null`) — the only
    /// change kind routing cares about: deletions skip language servers
    /// (there is no post-change content to resolve against), everything
    /// else resolves against the working tree.
    pub deleted: bool,
    /// Repo-relative path (`a/`/`b/` prefix stripped); for renames, the
    /// destination — the working tree only ever holds that one.
    pub path: String,
    /// True when git reported only a binary marker — no text hunks exist.
    pub binary: bool,
    /// Verbatim header lines of the file section: everything from the
    /// `diff --git` line up to (excluding) the first hunk — extended headers,
    /// `---`/`+++` lines, binary markers. Kept for byte-exact chunk
    /// reconstruction.
    pub header: String,
    /// The file's hunks, in diff order. Empty for binary files, empty new
    /// files, and mode-only changes.
    pub hunks: Vec<ParsedHunk>,
}

/// A hunk's line ranges on both diff sides — the span it covers.
///
/// The serde derives exist for the CLI's cache: [`HunkRef`](crate::HunkRef)
/// embeds the span, and the cached analysis must serialize whole.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct HunkSpan {
    /// First line of the hunk on the old side (1-based; 0 for an empty side).
    pub old_start: usize,
    /// Number of old-side lines the hunk covers.
    pub old_lines: usize,
    /// First line of the hunk on the new side (1-based; 0 for an empty side).
    pub new_start: usize,
    /// Number of new-side lines the hunk covers.
    pub new_lines: usize,
}

/// One hunk of one file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParsedHunk {
    /// Global sequential ID (file order, then hunk order), starting at 0.
    /// The LLM contract refers to hunks by these IDs.
    pub id: usize,
    /// The hunk's line ranges on both diff sides.
    pub span: HunkSpan,
    /// The hunk's lines with their change kind; content keeps the trailing
    /// newline (diffy's model).
    pub lines: Vec<HunkLine>,
    /// Verbatim hunk text: the `@@` line, all content lines, and any
    /// `\ No newline at end of file` markers. Kept for byte-exact chunk
    /// reconstruction.
    pub raw: String,
}

/// One line within a hunk (diffy's `Line`, owned).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HunkLine {
    /// Present in both the old and the new file.
    Context(String),
    /// Removed from the old file.
    Delete(String),
    /// Inserted into the new file.
    Insert(String),
}

/// Parse a raw git diff (the output of the git module's `fetch_diff`) into a
/// [`ParsedDiff`].
///
/// Empty input parses to zero files. Errors: input that isn't a git diff,
/// sections diffy can't parse, or a mismatch between the scanner's hunk
/// regions and diffy's hunks (which would mean one of the two views is
/// wrong).
pub fn parse_diff(raw: &str) -> Result<ParsedDiff, RediffError> {
    let mut files = Vec::new();
    let mut next_hunk_id = 0;

    for (index, section) in split_sections(raw)?.into_iter().enumerate() {
        let (header, hunk_raws) = split_section(&section);
        let file_patch = parse_section(&section, index)?;

        // The file's fate and path. Only the deletion flag matters
        // downstream; renames resolve to their destination — the working
        // tree only ever holds the new path, and the analysis resolves
        // against it. Rename/copy extended headers carry no `a/`/`b/`
        // prefix; git only emits copy headers with `--find-copies`, which
        // rediff never passes, so `Copy` is handled defensively.
        let (deleted, path) = match file_patch.operation() {
            FileOperation::Create(new) => (false, strip_prefix(new).to_owned()),
            FileOperation::Delete(old) => (true, strip_prefix(old).to_owned()),
            FileOperation::Modify { modified, .. } => (false, strip_prefix(modified).to_owned()),
            FileOperation::Rename { to, .. } | FileOperation::Copy { to, .. } => {
                (false, to.to_string())
            }
        };
        validate_path(index, &path)?;

        let hunks = match file_patch.patch() {
            PatchKind::Text(text_patch) => {
                if text_patch.hunks().len() != hunk_raws.len() {
                    return Err(RediffError::Parse(format!(
                        "section {index}: diffy found {} hunks, scanner found {}",
                        text_patch.hunks().len(),
                        hunk_raws.len()
                    )));
                }
                text_patch
                    .hunks()
                    .iter()
                    .zip(hunk_raws)
                    .map(|(hunk, raw)| {
                        let id = next_hunk_id;
                        next_hunk_id += 1;
                        let span = HunkSpan {
                            old_start: hunk.old_range().start(),
                            old_lines: hunk.old_range().len(),
                            new_start: hunk.new_range().start(),
                            new_lines: hunk.new_range().len(),
                        };
                        // Git writes a 0 start only for an empty side (the
                        // `,0` of a deletion or addition); a side claiming
                        // lines from line 0 describes no real file position.
                        // Reject here rather than carry line numbers
                        // downstream that nothing can resolve against.
                        if (span.old_lines > 0 && span.old_start == 0)
                            || (span.new_lines > 0 && span.new_start == 0)
                        {
                            return Err(RediffError::Parse(format!(
                                "section {index}: hunk claims lines from 0 \
                                 (`@@ -{},{} +{},{} @@`)",
                                span.old_start, span.old_lines, span.new_start, span.new_lines
                            )));
                        }
                        Ok(ParsedHunk {
                            id,
                            span,
                            lines: hunk
                                .lines()
                                .iter()
                                .map(|line| match line {
                                    Line::Context(content) => {
                                        HunkLine::Context(content.to_string())
                                    }
                                    Line::Delete(content) => HunkLine::Delete(content.to_string()),
                                    Line::Insert(content) => HunkLine::Insert(content.to_string()),
                                })
                                .collect(),
                            raw,
                        })
                    })
                    .collect::<Result<Vec<_>, RediffError>>()?
            }
            PatchKind::Binary(_) => Vec::new(),
        };

        files.push(ParsedFile {
            deleted,
            path,
            binary: file_patch.patch().is_binary(),
            header,
            hunks,
        });
    }

    Ok(ParsedDiff { files })
}

/// Split the raw diff into per-file sections at `diff --git` boundaries.
/// Each section is the verbatim text from its boundary line up to (but not
/// including) the next one. Blank lines before the first boundary are
/// tolerated; anything else before one is not a git diff.
fn split_sections(raw: &str) -> Result<Vec<String>, RediffError> {
    let mut sections: Vec<String> = Vec::new();
    let mut current = String::new();
    let mut in_section = false;

    for line in raw.split_inclusive('\n') {
        if line.starts_with("diff --git ") {
            if in_section {
                sections.push(std::mem::take(&mut current));
            }
            in_section = true;
        } else if !in_section && !line.trim().is_empty() {
            return Err(RediffError::Parse(
                "input does not start with a `diff --git` header".to_string(),
            ));
        }
        if in_section {
            current.push_str(line);
        }
    }
    if in_section {
        sections.push(current);
    }

    Ok(sections)
}

/// Split one file section into its verbatim header (everything before the
/// first `@@` hunk line) and the verbatim texts of its hunks.
fn split_section(section: &str) -> (String, Vec<String>) {
    let mut header = String::new();
    let mut hunks: Vec<String> = Vec::new();
    let mut current: Option<String> = None;

    for line in section.split_inclusive('\n') {
        if line.starts_with("@@ ") {
            // Start a new hunk region, finishing the previous one.
            if let Some(finished) = current.replace(String::new()) {
                hunks.push(finished);
            }
        }
        match &mut current {
            Some(text) => text.push_str(line),
            None => header.push_str(line),
        }
    }
    if let Some(text) = current {
        hunks.push(text);
    }

    (header, hunks)
}

/// Parse one file section with diffy; exactly one file patch must come back.
fn parse_section(section: &str, index: usize) -> Result<FilePatch<'_, str>, RediffError> {
    let mut patches = PatchSet::parse(section, ParseOptions::gitdiff());
    let file_patch = match patches.next() {
        None => {
            return Err(RediffError::Parse(format!(
                "section {index}: section produced no file patch"
            )));
        }
        Some(Err(err)) => {
            return Err(RediffError::Parse(format!("section {index}: {err}")));
        }
        Some(Ok(patch)) => patch,
    };
    if patches.next().is_some() {
        return Err(RediffError::Parse(format!(
            "section {index}: expected one file per section, got more"
        )));
    }
    Ok(file_patch)
}

/// Strip the `a/`/`b/` prefix diffy leaves on `---`/`+++` paths. Paths
/// without a separator (rename headers) come back unchanged.
fn strip_prefix(path: &str) -> &str {
    match path.split_once('/') {
        Some((_, rest)) => rest,
        None => path,
    }
}

/// Refuse a path that could escape the repo root: git never emits one in a
/// diff it produced, so an escaping path means malformed or hostile input.
/// Rejecting it here — the single choke point every parsed path passes —
/// keeps each consumer (`repo.join` in the analysis, the routing walk, the
/// CLI's scratch trees) safe by construction.
fn validate_path(index: usize, path: &str) -> Result<(), RediffError> {
    let escapes = Path::new(path).components().any(|component| {
        matches!(
            component,
            Component::ParentDir | Component::RootDir | Component::Prefix(_)
        )
    });
    if escapes {
        return Err(RediffError::Parse(format!(
            "section {index}: path `{path}` escapes the repository"
        )));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use super::*;

    const FIXTURES: [&str; 12] = [
        "modify.diff",
        "new-file.diff",
        "empty-new-file.diff",
        "no-trailing-newline.diff",
        "no-newline-modify.diff",
        "binary-new.diff",
        "binary-modify.diff",
        "delete.diff",
        "rename.diff",
        "mode-change.diff",
        "space-path.diff",
        "combined.diff",
    ];

    fn fixture(name: &str) -> String {
        std::fs::read_to_string(
            Path::new(env!("CARGO_MANIFEST_DIR"))
                .join("tests")
                .join("fixtures")
                .join(name),
        )
        .unwrap_or_else(|err| panic!("fixture {name}: {err}"))
    }

    fn parse_fixture(name: &str) -> ParsedDiff {
        parse_diff(&fixture(name)).unwrap_or_else(|err| panic!("parse {name}: {err}"))
    }

    /// Concatenate every verbatim slice back into diff text. For well-formed
    /// git output this must reproduce the input byte-for-byte — that's what
    /// makes chunk reconstruction lossless.
    fn reconstruct(parsed: &ParsedDiff) -> String {
        let mut out = String::new();
        for file in &parsed.files {
            out.push_str(&file.header);
            for hunk in &file.hunks {
                out.push_str(&hunk.raw);
            }
        }
        out
    }

    #[test]
    fn raw_text_tiles_the_input_exactly() {
        for name in FIXTURES {
            let raw = fixture(name);
            let parsed = parse_fixture(name);
            assert_eq!(reconstruct(&parsed), raw, "tiling mismatch for {name}");
        }
    }

    #[test]
    fn modification() {
        let parsed = parse_fixture("modify.diff");
        assert_eq!(parsed.files.len(), 1);
        let file = &parsed.files[0];
        assert!(!file.deleted);
        assert_eq!(file.path, "f.txt");
        assert!(!file.binary);
        assert!(file.header.starts_with("diff --git a/f.txt b/f.txt\n"));

        assert_eq!(file.hunks.len(), 1);
        let hunk = &file.hunks[0];
        assert_eq!(hunk.id, 0);
        assert_eq!(
            hunk.span,
            HunkSpan {
                old_start: 1,
                old_lines: 10,
                new_start: 1,
                new_lines: 10,
            }
        );
        assert!(hunk.raw.starts_with("@@ "));

        let contexts = hunk
            .lines
            .iter()
            .filter(|line| matches!(line, HunkLine::Context(_)))
            .count();
        let deletes = hunk
            .lines
            .iter()
            .filter(|line| matches!(line, HunkLine::Delete(_)))
            .count();
        let inserts = hunk
            .lines
            .iter()
            .filter(|line| matches!(line, HunkLine::Insert(_)))
            .count();
        assert_eq!((contexts, deletes, inserts), (8, 2, 2));
        assert_eq!(hunk.lines[0], HunkLine::Context("l1\n".to_string()));
        assert_eq!(hunk.lines[1], HunkLine::Delete("l2\n".to_string()));
        assert_eq!(hunk.lines[2], HunkLine::Insert("CHANGED\n".to_string()));
    }

    #[test]
    fn creation_and_empty_files() {
        let parsed = parse_fixture("new-file.diff");
        let file = &parsed.files[0];
        assert!(!file.deleted);
        assert_eq!(file.path, "new.txt");
        assert!(file.header.contains("new file mode 100644"));
        assert!(file.header.contains("--- /dev/null\n"));
        assert!(file.header.contains("+++ b/new.txt\n"));
        assert_eq!(file.hunks.len(), 1);
        let hunk = &file.hunks[0];
        assert_eq!(
            hunk.span,
            HunkSpan {
                old_start: 0,
                old_lines: 0,
                new_start: 1,
                new_lines: 2,
            }
        );
        assert_eq!(hunk.lines[0], HunkLine::Insert("hello\n".to_string()));

        // Empty new file: header lines only, no hunks (that's git's shape).
        let parsed = parse_fixture("empty-new-file.diff");
        let file = &parsed.files[0];
        assert!(!file.deleted);
        assert_eq!(file.path, "empty.txt");
        assert_eq!(file.hunks.len(), 0);
    }

    #[test]
    fn deletions() {
        let parsed = parse_fixture("delete.diff");
        let file = &parsed.files[0];
        assert!(file.deleted);
        assert_eq!(file.path, "gone.txt");
        assert_eq!(file.hunks.len(), 1);
        let hunk = &file.hunks[0];
        assert_eq!(
            hunk.span,
            HunkSpan {
                old_start: 1,
                old_lines: 2,
                new_start: 0,
                new_lines: 0,
            }
        );
        assert_eq!(hunk.lines[0], HunkLine::Delete("gone\n".to_string()));
    }

    #[test]
    fn renames_resolve_to_the_destination_path() {
        let parsed = parse_fixture("rename.diff");
        let file = &parsed.files[0];
        // The working tree only ever holds the destination: the source
        // path carries no information the analysis needs.
        assert!(!file.deleted);
        assert_eq!(file.path, "new.txt");
        assert_eq!(file.hunks.len(), 1);
        let hunk = &file.hunks[0];
        assert_eq!(
            hunk.span,
            HunkSpan {
                old_start: 5,
                old_lines: 4,
                new_start: 5,
                new_lines: 4,
            }
        );
    }

    #[test]
    fn binary_files_are_flagged_without_hunks() {
        for (name, path) in [
            ("binary-new.diff", "b.dat"),
            ("binary-modify.diff", "b.dat"),
        ] {
            let parsed = parse_fixture(name);
            let file = &parsed.files[0];
            assert!(file.binary, "{name}");
            assert_eq!(file.path, path);
            assert_eq!(file.hunks.len(), 0);
            assert!(file.header.contains("Binary files "));
        }
    }

    #[test]
    fn mode_only_changes_have_no_hunks() {
        let parsed = parse_fixture("mode-change.diff");
        let file = &parsed.files[0];
        assert!(!file.deleted);
        assert_eq!(file.path, "script.sh");
        assert!(!file.binary);
        assert_eq!(file.hunks.len(), 0);
        assert!(file.header.contains("old mode 100644"));
        assert!(file.header.contains("new mode 100755"));
    }

    #[test]
    fn paths_with_spaces_come_back_clean() {
        // Git appends a trailing tab to `---`/`+++` lines for paths with
        // spaces; diffy trims it, so parsed paths stay exact.
        let parsed = parse_fixture("space-path.diff");
        let file = &parsed.files[0];
        assert!(!file.deleted);
        assert_eq!(file.path, "my file.txt");
        assert!(!file.path.contains('\t'));
    }

    #[test]
    fn no_newline_markers_stay_in_raw_but_not_in_lines() {
        let parsed = parse_fixture("no-trailing-newline.diff");
        let hunk = &parsed.files[0].hunks[0];
        assert_eq!(hunk.lines, [HunkLine::Insert("tail".to_string())]);
        assert!(hunk.raw.ends_with("+tail\n\\ No newline at end of file\n"));

        let parsed = parse_fixture("no-newline-modify.diff");
        let hunk = &parsed.files[0].hunks[0];
        assert_eq!(
            hunk.lines,
            [
                HunkLine::Context("a\n".to_string()),
                HunkLine::Context("b\n".to_string()),
                HunkLine::Delete("c\n".to_string()),
                HunkLine::Insert("c".to_string()),
            ]
        );
        assert_eq!(hunk.raw.matches("\\ No newline at end of file").count(), 1);
    }

    #[test]
    fn combined_diff_gets_global_hunk_ids_in_order() {
        // The realistic fetch_diff shape: tracked modify + delete, then
        // synthesized untracked additions (text, binary, empty).
        let parsed = parse_fixture("combined.diff");
        let changes: Vec<_> = parsed
            .files
            .iter()
            .map(|file| (file.deleted, file.path.clone(), file.binary))
            .collect();
        assert_eq!(
            changes,
            [
                (false, "f.txt".to_string(), false),
                (true, "gone.txt".to_string(), false),
                (false, "synth-new.txt".to_string(), false),
                (false, "synth-bin.dat".to_string(), true),
                (false, "synth-empty.txt".to_string(), false),
            ]
        );

        let ids: Vec<_> = parsed
            .files
            .iter()
            .flat_map(|f| f.hunks.iter().map(|h| h.id))
            .collect();
        assert_eq!(ids, [0, 1, 2]);
    }

    #[test]
    fn escaping_paths_are_rejected() {
        // Git never emits these in a diff it produced; a path that could
        // leave the repo means malformed or hostile input — the parse
        // boundary refuses it before any consumer joins it onto a root.
        assert!(validate_path(0, "../escape.txt").is_err());
        assert!(validate_path(0, "/etc/passwd").is_err());
        assert!(validate_path(0, "a/../../out.txt").is_err());
        assert!(validate_path(0, "src/main.rs").is_ok());
        // `..` inside a name is an ordinary path, not a traversal.
        assert!(validate_path(0, "a..b.txt").is_ok());
        assert!(validate_path(0, "src/..hidden/x.rs").is_ok());
    }

    #[test]
    fn empty_input_parses_to_no_files() {
        let parsed = parse_diff("").expect("empty input");
        assert_eq!(parsed.files.len(), 0);
    }

    #[test]
    fn non_git_input_is_rejected() {
        let err = parse_diff("just some text\n").expect_err("must fail");
        assert!(matches!(err, RediffError::Parse(_)), "{err:?}");
    }

    #[test]
    fn broken_hunks_are_rejected() {
        // The hunk header claims five lines per side; only one follows.
        let broken = "diff --git a/x b/x\n--- a/x\n+++ b/x\n@@ -1,5 +1,5 @@\n+only\n";
        let err = parse_diff(broken).expect_err("must fail");
        assert!(matches!(err, RediffError::Parse(_)), "{err:?}");
    }

    #[test]
    fn hunks_claiming_lines_from_zero_are_rejected() {
        // `+0,2`: a side starting at line 0 with content describes no real
        // file position (git writes 0 only for empty sides) — carried
        // downstream it would underflow every 1-based → 0-based mapping.
        let broken = "diff --git a/x b/x\n--- a/x\n+++ b/x\n@@ -1,1 +0,2 @@\n-a\n+b\n+c\n";
        let err = parse_diff(broken).expect_err("must fail");
        assert!(matches!(err, RediffError::Parse(_)), "{err:?}");
    }
}
