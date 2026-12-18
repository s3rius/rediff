//! Review comments on disk (§6.4): one JSON file per review — the repo
//! and the target — under `dirs::data_dir()/rediff-desktop/comments/`.
//! The review page reads its file when the session starts and writes it
//! on every change, so a comment outlives the app: closing and reopening
//! the same diff reads the same comments back. Comments are the
//! reviewer's work, not a convenience, so they live under the data
//! directory — a cache clean must never take them. Every disk problem
//! is non-fatal: a missing file is an empty review, a broken one warns
//! and reads empty — the same rules the split cache and the recents
//! follow.

use std::{
    fmt::Write as _,
    fs,
    io::Write as _,
    path::{Path, PathBuf},
};

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::{
    screens::review::{DiffComment, side_name},
    worker::ReviewTarget,
};
use gpui_kit::component::diff::DiffSide;

/// The filename digest's version: a future shape gets a new version and
/// never reads an old file.
const KEY_VERSION: &[u8] = b"rediff-comments-v1\n";

/// The on-disk shape: the side as the clipboard spells it.
#[derive(Debug, Serialize, Deserialize)]
struct StoredComment {
    path: String,
    side: String,
    start: usize,
    end: usize,
    text: String,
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
        }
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
            r#"{"comments":[{"path":"f","side":"third","start":1,"end":1,"text":"t"}]}"#,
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
}
