//! Review comments on disk: one JSON file per review — the repo
//! and the target — under `dirs::data_dir()/rediff-desktop/comments/`.
//! Comments are scoped to one review (one change set: a branch or the
//! working tree) and never cross it — opening a branch reads back the
//! comments left on that branch alone. The review page reads its file
//! when the session starts and writes it on every change, so a comment
//! outlives the app: closing and reopening the same diff reads the same
//! comments back. Comments are the reviewer's work, not a convenience,
//! so they live under the data directory — a cache clean must never
//! take them. Every disk problem is non-fatal: a missing file is an
//! empty review, a broken one warns and reads empty — the same rules
//! the split cache and the recents follow.
//!
//! A comment also carries the content of the lines it covers as it
//! stood when it was written ([`DiffComment::line_content`]): when the
//! split moves on and the lines at the comment's position read
//! differently, the screen marks the comment outdated — the content is
//! what the judgement compares.
//!
//! The comment's shape, its identity, and its clipboard formatting live
//! here too — beside the store, so the storage never reaches up into a
//! screen.

use std::{
    fmt::Write as _,
    fs,
    io::Write as _,
    path::{Path, PathBuf},
};

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::worker::ReviewTarget;
use gpui_kit::component::diff::DiffSide;

/// A reviewer's comment on one diff range: the file path, the side, the
/// one-based source lines it covers (inclusive — a single line is a
/// range of one), the text, and the content of the covered lines as it
/// stood when the comment was written. The card and the composer ride
/// the range's last line, and the copy control lists every range. The
/// store spans every chunk of the review's split: a comment shows in
/// whichever chunk's view carries its lines — the lines are the same
/// lines wherever the split renders them.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiffComment {
    pub path: String,
    pub side: DiffSide,
    pub start: usize,
    pub end: usize,
    pub text: String,
    /// The covered lines' content when the comment was written — each
    /// line's text without its ending, joined by newlines (`start`
    /// through `end` on [`DiffComment::side`], inclusive). The screen
    /// re-resolves the range against the split and marks the comment
    /// outdated when the content no longer matches; an empty string
    /// stands for "not resolved at write time".
    pub line_content: String,
}

impl DiffComment {
    /// Whether this comment is the one at the given range — the single
    /// identity check the store, the composer, and the cards share.
    pub fn covers(&self, path: &str, side: DiffSide, start: usize, end: usize) -> bool {
        self.path == path && self.side == side && self.start == start && self.end == end
    }
}

/// A comment's identity everywhere downstream: the range spelled out —
/// the annotation id the diff's cards and composer are found by, the
/// sidebar's row keys, and the outdated set's entries. The id names the
/// whole range, so two comments ending on one line never cross wires.
pub fn comment_id(path: &str, side: DiffSide, start: usize, end: usize) -> String {
    format!("comment-{}-{}-{start}-{end}", path, side_name(side))
}

/// The content of a range's lines as one string: each line's text
/// without its ending, joined by newlines — the shape
/// [`DiffComment::line_content`] stores and the outdated judgement
/// compares against.
pub fn lines_content(lines: impl IntoIterator<Item = impl AsRef<str>>) -> String {
    lines
        .into_iter()
        .map(|line| line.as_ref().to_owned())
        .collect::<Vec<_>>()
        .join("\n")
}

/// A side's name as the clipboard and annotation ids spell it.
pub const fn side_name(side: DiffSide) -> &'static str {
    match side {
        DiffSide::Original => "original",
        DiffSide::Modified => "modified",
    }
}

/// Every comment as clipboard text with its position: the path, line and
/// side on one line, the comment's lines under it, a blank line between
/// comments.
pub fn comments_clipboard<'a, I>(comments: I) -> String
where
    I: IntoIterator<Item = &'a DiffComment>,
{
    let mut out = String::new();
    for comment in comments {
        let position = if comment.start == comment.end {
            format!(
                "{}:{} ({})",
                comment.path,
                comment.start,
                side_name(comment.side)
            )
        } else {
            format!(
                "{}:{}-{} ({})",
                comment.path,
                comment.start,
                comment.end,
                side_name(comment.side)
            )
        };
        let _ = writeln!(out, "{position}");
        for line in comment.text.lines() {
            let _ = writeln!(out, "{line}");
        }
        out.push('\n');
    }
    out
}

/// The filename digest's version: a future shape gets a new version and
/// never reads an old file. v2 carries [`DiffComment::line_content`] —
/// the line content the outdated judgement compares against.
const KEY_VERSION: &[u8] = b"rediff-comments-v2\n";

/// The on-disk shape: the side as the clipboard spells it.
#[derive(Debug, Serialize, Deserialize)]
struct StoredComment {
    path: String,
    side: String,
    start: usize,
    end: usize,
    text: String,
    line_content: String,
}

#[derive(Debug, Default, Serialize, Deserialize)]
struct CommentFile {
    comments: Vec<StoredComment>,
}

/// The file for one review, under the data directory's `comments/`,
/// created on demand by the writer. `None` when the platform provides
/// no data directory — comments then live in memory alone.
pub fn file_for(repo: &Path, target: &ReviewTarget) -> Option<PathBuf> {
    let dir = dirs::data_dir()?.join("rediff-desktop").join("comments");
    Some(dir.join(file_name(repo, target)))
}

/// The filename's derivation, pure: a sha256 digest over the version,
/// the canonicalized repo path and the target — the same review always
/// lands on the same file, and two reviews never share one. The
/// canonicalization keeps a symlinked repo on one identity; a path
/// that cannot be read stands as it is.
fn file_name(repo: &Path, target: &ReviewTarget) -> String {
    let repo = repo.canonicalize().unwrap_or_else(|_| repo.to_path_buf());
    let mut hasher = Sha256::new();
    hasher.update(KEY_VERSION);
    hasher.update(repo.display().to_string().as_bytes());
    hasher.update([0]);
    match target {
        ReviewTarget::WorkingTree => hasher.update(b"working-tree"),
        ReviewTarget::Branch { branch } => {
            hasher.update(b"branch:");
            hasher.update(branch.as_bytes());
        }
        ReviewTarget::PullRequest { number, .. } => {
            // The number alone: a retitled pull request keeps the
            // comments left on it.
            hasher.update(b"pull-request:");
            hasher.update(number.to_string().as_bytes());
        }
    }
    let mut hex = String::with_capacity(64);
    for byte in hasher.finalize() {
        // Writing to a `String` never fails.
        let _ = write!(hex, "{byte:02x}");
    }
    format!("{hex}.json")
}

/// Load one review's comments. A missing file is simply an empty review
/// — the first change writes it; a broken one warns and reads empty,
/// never fatal.
pub fn load(path: &Path) -> Vec<DiffComment> {
    let raw = match fs::read_to_string(path) {
        Ok(raw) => raw,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Vec::new(),
        Err(err) => {
            tracing::warn!("cannot read the comments file {}: {err}", path.display());
            return Vec::new();
        }
    };
    match serde_json::from_str::<CommentFile>(&raw) {
        Ok(file) => file
            .comments
            .into_iter()
            .filter_map(stored_to_comment)
            .collect(),
        Err(err) => {
            tracing::warn!(
                "ignoring the corrupt comments file {}: {err}",
                path.display()
            );
            Vec::new()
        }
    }
}

/// Write one review's comments — atomically: a temp file in the same
/// directory, renamed over the target, so an interrupted write never
/// leaves a truncated file behind (the split cache's own rule). `false`
/// when the write did not happen; every failure step warns and the temp
/// file removes itself when dropped.
pub fn save(path: &Path, comments: &[DiffComment]) -> bool {
    let file = CommentFile {
        comments: comments.iter().map(comment_to_stored).collect(),
    };
    let raw = match serde_json::to_string_pretty(&file) {
        Ok(raw) => raw,
        Err(err) => {
            tracing::warn!(
                "cannot serialize the comments for {}: {err}",
                path.display()
            );
            return false;
        }
    };
    let Some(dir) = path.parent() else {
        tracing::warn!("cannot determine the directory of {}", path.display());
        return false;
    };
    if let Err(err) = fs::create_dir_all(dir) {
        tracing::warn!(
            "cannot create the comments directory {}: {err}",
            dir.display()
        );
        return false;
    }
    let mut tmp = match tempfile::NamedTempFile::new_in(dir) {
        Ok(tmp) => tmp,
        Err(err) => {
            tracing::warn!(
                "cannot create a temp comments file in {}: {err}",
                dir.display()
            );
            return false;
        }
    };
    if let Err(err) = tmp.write_all(raw.as_bytes()) {
        tracing::warn!("cannot write the temp comments file: {err}");
        return false;
    }
    if let Err(err) = fs::rename(tmp.path(), path) {
        tracing::warn!("cannot replace the comments file {}: {err}", path.display());
        return false;
    }
    true
}

fn comment_to_stored(comment: &DiffComment) -> StoredComment {
    StoredComment {
        path: comment.path.clone(),
        side: side_name(comment.side).to_owned(),
        start: comment.start,
        end: comment.end,
        text: comment.text.clone(),
        line_content: comment.line_content.clone(),
    }
}

fn stored_to_comment(stored: StoredComment) -> Option<DiffComment> {
    let side = match stored.side.as_str() {
        // The spellings [`side_name`] writes.
        "original" => DiffSide::Original,
        "modified" => DiffSide::Modified,
        // A side this build does not know: an entry from a future shape —
        // skipped rather than guessed at.
        _ => return None,
    };
    Some(DiffComment {
        path: stored.path,
        side,
        start: stored.start,
        end: stored.end,
        text: stored.text,
        line_content: stored.line_content,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn comment(path: &str, side: DiffSide, start: usize, end: usize, text: &str) -> DiffComment {
        DiffComment {
            path: path.to_owned(),
            side,
            start,
            end,
            text: text.to_owned(),
            // The covered lines' content as it stood at write time — the
            // fixtures comment on lines that read as their number.
            line_content: lines_content((start..=end).map(|n| format!("line {n}"))),
        }
    }

    #[test]
    fn the_comment_id_names_the_whole_range() {
        // The id spells the range out — the identity the annotation, the
        // sidebar row, and the outdated set share.
        assert_eq!(
            comment_id("f.txt", DiffSide::Modified, 8, 10),
            "comment-f.txt-modified-8-10"
        );
        assert_eq!(
            comment_id("src/a.rs", DiffSide::Original, 3, 3),
            "comment-src/a.rs-original-3-3"
        );
    }

    #[test]
    fn line_content_joins_the_covered_lines() {
        // A single line is its content alone; a range joins with
        // newlines — the shape the outdated judgement compares.
        assert_eq!(lines_content(["line 10"]), "line 10");
        assert_eq!(lines_content(["a", "b", "c"]), "a\nb\nc");
        assert_eq!(lines_content(Vec::<String>::new()), "");
    }

    #[test]
    fn comments_carry_their_positions_to_the_clipboard() {
        let comments = vec![
            comment(
                "a.py",
                DiffSide::Modified,
                10,
                12,
                "keep tests together\nwith their prod change",
            ),
            comment("b.py", DiffSide::Original, 3, 3, "use the shared client"),
        ];
        // A range reads as `start-end`, a single line as just its line.
        assert_eq!(
            comments_clipboard(&comments),
            "a.py:10-12 (modified)\n\
             keep tests together\n\
             with their prod change\n\
             \n\
             b.py:3 (original)\n\
             use the shared client\n\
             \n"
        );
    }

    #[test]
    fn comments_round_trip_through_the_file() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("comments.json");
        let comments = vec![
            comment("src/main.rs", DiffSide::Modified, 10, 10, "check this"),
            comment(
                "src/lib.rs",
                DiffSide::Original,
                3,
                8,
                "keep them\ntogether",
            ),
        ];
        assert!(save(&path, &comments), "the write happens");
        assert_eq!(load(&path), comments, "the store reads back verbatim");
        // And the atomic write leaves no temp file behind.
        assert_eq!(fs::read_dir(dir.path()).expect("read dir").count(), 1);
        // An empty store writes an empty file — deleting the last
        // comment persists the deletion, not a stale file.
        assert!(save(&path, &[]));
        assert!(
            load(&path).is_empty(),
            "the deletion persisted, not a stale file"
        );
    }

    #[test]
    fn a_missing_or_broken_file_reads_empty() {
        let dir = tempfile::tempdir().expect("tempdir");
        assert!(
            load(&dir.path().join("nosuch.json")).is_empty(),
            "a missing file is an empty review"
        );
        let broken = dir.path().join("broken.json");
        fs::write(&broken, "{ not json").expect("writes");
        assert!(
            load(&broken).is_empty(),
            "a broken file warns and reads empty"
        );
        let future = dir.path().join("future.json");
        fs::write(
            &future,
            r#"{"comments":[{"path":"f","side":"third","start":1,"end":1,"text":"t","line_content":"x"}]}"#,
        )
        .expect("writes");
        assert!(
            load(&future).is_empty(),
            "an entry with a side this build does not know is skipped"
        );
    }

    #[test]
    fn the_same_review_lands_on_the_same_file() {
        let repo = Path::new("/repos/demo");
        let tree = file_name(repo, &ReviewTarget::WorkingTree);
        assert_eq!(
            tree,
            file_name(Path::new("/repos/demo"), &ReviewTarget::WorkingTree),
            "the same review derives the same file"
        );
        assert_ne!(
            tree,
            file_name(
                repo,
                &ReviewTarget::Branch {
                    branch: "main".to_owned()
                }
            ),
            "the target changes the file"
        );
        assert_ne!(
            tree,
            file_name(Path::new("/repos/other"), &ReviewTarget::WorkingTree),
            "the repo changes the file"
        );
        assert_ne!(
            file_name(
                repo,
                &ReviewTarget::Branch {
                    branch: "a".to_owned()
                }
            ),
            file_name(
                repo,
                &ReviewTarget::Branch {
                    branch: "b".to_owned()
                }
            ),
            "one branch does not share another's file"
        );
    }

    #[test]
    fn a_pull_request_review_keeps_its_file_across_retitles() {
        let repo = Path::new("/repos/demo");
        let pr = |number: u64, title: &str| ReviewTarget::PullRequest {
            number,
            title: title.to_owned(),
            base: "main".to_owned(),
        };
        // The title is display, not identity: a retitled pull request
        // reads back the comments left on it.
        assert_eq!(
            file_name(repo, &pr(12, "Add a thing")),
            file_name(repo, &pr(12, "Add a different thing")),
        );
        // The number is: one pull request does not share another's
        // file, and neither does a branch of the same name.
        assert_ne!(file_name(repo, &pr(12, "x")), file_name(repo, &pr(13, "x")),);
        assert_ne!(
            file_name(repo, &pr(12, "x")),
            file_name(
                repo,
                &ReviewTarget::Branch {
                    branch: "12".to_owned()
                }
            ),
        );
    }
}
