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
///
/// A comment also carries its author's face: the [`DiffComment::author`]
/// name and the [`DiffComment::avatar_url`] image stamped when the
/// comment was written — the reviewer's identity at write time, kept
/// with the comment for as long as it stands. [`DiffComment::published`]
/// says whether GitHub already carries the comment: the publish
/// carries exactly the ones that stand unpublished.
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
    /// The author's display name, stamped at write time from the
    /// repository's git identity (falling back to the signed-in GitHub
    /// account). Empty when neither names the reviewer.
    pub author: String,
    /// The author's avatar image URL, when the reviewer's GitHub
    /// account carries one — `None` renders the author's initial in its
    /// place.
    pub avatar_url: Option<String>,
    /// Whether GitHub already carries this comment: the publish
    /// carries the unpublished ones and marks them so after it lands.
    pub published: bool,
    /// The ID GitHub's comment carries — the deletion's key, captured
    /// when a publish posts the comment on its own. `None` for a
    /// comment GitHub carries without a captured ID (a review's inline
    /// comments, a publish from before the ID was captured): the
    /// publish matches the file, the anchor, and the text against the
    /// pull request's comments to find it then.
    pub github_id: Option<u64>,
}

/// The reviewer behind the comments: the identity the repository's git
/// config carries, plus the signed-in GitHub account's login and avatar.
/// The review screen reads it once when the session starts and stamps
/// every comment it writes with it.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Reviewer {
    /// `git config user.name`.
    pub name: Option<String>,
    /// `git config user.email`.
    pub email: Option<String>,
    /// The signed-in GitHub account's login, when there is one.
    pub login: Option<String>,
    /// The signed-in account's avatar URL, when GitHub reports one.
    pub avatar_url: Option<String>,
}

impl Reviewer {
    /// The display name a comment is stamped with: the git name first,
    /// then the GitHub login, then the email's local part — the first
    /// that names the reviewer. Empty when none does.
    #[must_use]
    pub fn display_name(&self) -> String {
        self.name
            .clone()
            .or_else(|| self.login.clone())
            .or_else(|| {
                self.email.as_deref().map(|email| {
                    email
                        .split('@')
                        .next()
                        .filter(|local| !local.is_empty())
                        .unwrap_or(email)
                        .to_owned()
                })
            })
            .unwrap_or_default()
    }

    /// The avatar image URL for the reviewer's comments: the URL the
    /// GitHub API reported for the signed-in account — fetched at
    /// sign-in, or stood back in the store by the review screen's
    /// backfill for a sign-in stored before the field existed. The web
    /// endpoint's `<login>.png` page is not an avatar source: the API's
    /// report is. `None` until the API reports one: the comment renders
    /// the author's initial in its place.
    #[must_use]
    pub fn avatar(&self) -> Option<String> {
        self.avatar_url.clone()
    }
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

/// A comment deleted locally that GitHub may still carry: the deleted
/// comment's identity — the range it spoke to, its text, and its face —
/// plus the GitHub comment's ID when the publish captured one. The ID
/// deletes directly; without one, the publish matches the file, the
/// anchor, and the text against the pull request's comments and deletes
/// what it finds. The queue stands until a publish lands: a crash
/// between the deletion and the publish leaves it to delete on the
/// next one — and until then, the list offers the comment's
/// restoration.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PendingDeletion {
    /// The commented file's repository-relative path.
    pub path: String,
    /// The diff side the comment rode.
    pub side: DiffSide,
    /// The range's first line, as the comment's identity spells it.
    pub start: usize,
    /// The range's last line — the anchor the publish anchored GitHub's
    /// comment at, and the match reads.
    pub end: usize,
    /// The comment's text — the match reads it beside the file and the
    /// anchor.
    pub text: String,
    /// The lines' content as the comment stood when it was written —
    /// the baseline a restoration's outdated verdict is judged against.
    pub line_content: String,
    /// The comment's author name, stamped at write time.
    pub author: String,
    /// The author's avatar image URL, when one was stamped.
    pub avatar_url: Option<String>,
    /// The GitHub comment's ID, when the publish captured one.
    pub github_id: Option<u64>,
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
/// the line content the outdated judgement compares against. The author,
/// avatar, and published fields joined v2 additively — every one reads
/// with a default when an old file stands without it, so the comments
/// written before them survive the shape.
const KEY_VERSION: &[u8] = b"rediff-comments-v2\n";

/// The on-disk shape: the side as the clipboard spells it. The fields
/// v2 grew later (`author`, `avatar_url`, `published`) carry serde
/// defaults — a file written before them reads back with the defaults
/// standing in, never rejected.
#[derive(Debug, Serialize, Deserialize)]
struct StoredComment {
    path: String,
    side: String,
    start: usize,
    end: usize,
    text: String,
    line_content: String,
    #[serde(default)]
    author: String,
    #[serde(default)]
    avatar_url: Option<String>,
    #[serde(default)]
    published: bool,
    #[serde(default)]
    github_id: Option<u64>,
}

/// A pending deletion as the file carries it: the deleted comment's
/// identity, its text, and its face, plus the GitHub ID when the
/// publish captured one. The side reads as the clipboard spells it.
#[derive(Debug, Serialize, Deserialize)]
struct StoredDeletion {
    path: String,
    side: String,
    start: usize,
    end: usize,
    text: String,
    #[serde(default)]
    line_content: String,
    #[serde(default)]
    author: String,
    #[serde(default)]
    avatar_url: Option<String>,
    #[serde(default)]
    github_id: Option<u64>,
}

#[derive(Debug, Default, Serialize, Deserialize)]
struct CommentFile {
    comments: Vec<StoredComment>,
    /// The deletions GitHub may still carry — the queue the publish
    /// empties. A file written before them reads with none standing in.
    #[serde(default)]
    deleted: Vec<StoredDeletion>,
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

/// Load one review's comments and its pending deletions. A missing
/// file is simply an empty review — the first change writes it; a broken
/// one warns and reads empty, never fatal.
pub fn load(path: &Path) -> (Vec<DiffComment>, Vec<PendingDeletion>) {
    let empty = (Vec::new(), Vec::new());
    let raw = match fs::read_to_string(path) {
        Ok(raw) => raw,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return empty,
        Err(err) => {
            tracing::warn!("cannot read the comments file {}: {err}", path.display());
            return empty;
        }
    };
    match serde_json::from_str::<CommentFile>(&raw) {
        Ok(file) => (
            file.comments
                .into_iter()
                .filter_map(stored_to_comment)
                .collect(),
            file.deleted
                .into_iter()
                .filter_map(stored_deletion_to_pending)
                .collect(),
        ),
        Err(err) => {
            tracing::warn!(
                "ignoring the corrupt comments file {}: {err}",
                path.display()
            );
            empty
        }
    }
}

/// Write one review's comments and its pending deletions — atomically:
/// a temp file in the same directory, renamed over the target, so an
/// interrupted write never leaves a truncated file behind (the split
/// cache's own rule). `false` when the write did not happen; every
/// failure step warns and the temp file removes itself when dropped.
pub fn save(path: &Path, comments: &[DiffComment], deletions: &[PendingDeletion]) -> bool {
    let file = CommentFile {
        comments: comments.iter().map(comment_to_stored).collect(),
        deleted: deletions.iter().map(pending_to_stored_deletion).collect(),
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
        author: comment.author.clone(),
        avatar_url: comment.avatar_url.clone(),
        published: comment.published,
        github_id: comment.github_id,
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
        author: stored.author,
        // The retired web-endpoint stamp goes: the comment stops asking
        // for it, and the API's avatar stands in its place.
        avatar_url: stored.avatar_url.filter(|url| !retired_avatar_url(url)),
        published: stored.published,
        github_id: stored.github_id,
    })
}

fn pending_to_stored_deletion(deletion: &PendingDeletion) -> StoredDeletion {
    StoredDeletion {
        path: deletion.path.clone(),
        side: side_name(deletion.side).to_owned(),
        start: deletion.start,
        end: deletion.end,
        text: deletion.text.clone(),
        line_content: deletion.line_content.clone(),
        author: deletion.author.clone(),
        avatar_url: deletion.avatar_url.clone(),
        github_id: deletion.github_id,
    }
}

fn stored_deletion_to_pending(stored: StoredDeletion) -> Option<PendingDeletion> {
    let side = match stored.side.as_str() {
        // The spellings [`side_name`] writes.
        "original" => DiffSide::Original,
        "modified" => DiffSide::Modified,
        // A side this build does not know: an entry from a future shape —
        // skipped rather than guessed at.
        _ => return None,
    };
    Some(PendingDeletion {
        path: stored.path,
        side,
        start: stored.start,
        end: stored.end,
        text: stored.text,
        line_content: stored.line_content,
        author: stored.author,
        // The retired web-endpoint stamp goes, as it does for a comment.
        avatar_url: stored.avatar_url.filter(|url| !retired_avatar_url(url)),
        github_id: stored.github_id,
    })
}

/// Whether a stored avatar URL is the retired web-endpoint form —
/// `https://github.com/<login>.png…`: the URL the reviewer's fallback
/// used to build before avatars came from the API. The API never
/// reports an avatar on github.com — always on the avatar CDN — so the
/// check never touches a real URL; a stamped one is discarded on load
/// and the request itself is not one the app makes any more.
fn retired_avatar_url(url: &str) -> bool {
    url.starts_with("https://github.com/") && url.contains(".png")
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
            author: "Serhiy S.".to_owned(),
            avatar_url: Some("https://avatars.githubusercontent.com/u/1?v=4".to_owned()),
            published: false,
            github_id: None,
        }
    }

    fn pending(
        path: &str,
        side: DiffSide,
        start: usize,
        end: usize,
        text: &str,
    ) -> PendingDeletion {
        PendingDeletion {
            path: path.to_owned(),
            side,
            start,
            end,
            text: text.to_owned(),
            line_content: String::new(),
            author: String::new(),
            avatar_url: None,
            github_id: None,
        }
    }

    #[test]
    fn the_reviewer_names_themselves_by_the_first_identity_that_stands() {
        // The git name leads.
        let reviewer = Reviewer {
            name: Some("Serhiy S.".to_owned()),
            email: Some("serhiy@example.com".to_owned()),
            login: Some("s3rius".to_owned()),
            avatar_url: None,
        };
        assert_eq!(reviewer.display_name(), "Serhiy S.");
        // No git name: the GitHub login stands in.
        let reviewer = Reviewer {
            login: Some("s3rius".to_owned()),
            email: Some("serhiy@example.com".to_owned()),
            ..Reviewer::default()
        };
        assert_eq!(reviewer.display_name(), "s3rius");
        // Neither: the email's local part.
        let reviewer = Reviewer {
            email: Some("serhiy@example.com".to_owned()),
            ..Reviewer::default()
        };
        assert_eq!(reviewer.display_name(), "serhiy");
        // Nothing at all: no name.
        assert_eq!(Reviewer::default().display_name(), "");
    }

    #[test]
    fn the_reviewers_avatar_is_the_api_reported_url_alone() {
        // The API's report stands as it is.
        let reviewer = Reviewer {
            login: Some("s3rius".to_owned()),
            avatar_url: Some("https://avatars.githubusercontent.com/u/1?v=4".to_owned()),
            ..Reviewer::default()
        };
        assert_eq!(
            reviewer.avatar().as_deref(),
            Some("https://avatars.githubusercontent.com/u/1?v=4")
        );
        // A login alone builds no avatar: the web endpoint's `<login>.png`
        // page is not a source — the API's report is, and until it
        // arrives the comment renders the initial.
        let reviewer = Reviewer {
            login: Some("s3rius".to_owned()),
            ..Reviewer::default()
        };
        assert_eq!(reviewer.avatar(), None);
        // Neither: no avatar — the comment renders the initial.
        assert_eq!(Reviewer::default().avatar(), None);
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
        assert!(save(&path, &comments, &[]), "the write happens");
        assert_eq!(
            load(&path),
            (comments, Vec::new()),
            "the store reads back verbatim"
        );
        // The author, the avatar, and the published flag ride along.
        let raw = fs::read_to_string(&path).expect("read");
        assert!(raw.contains("Serhiy S."), "the author is on disk: {raw}");
        assert!(raw.contains("published"), "the flag is on disk: {raw}");
        // And the atomic write leaves no temp file behind.
        assert_eq!(fs::read_dir(dir.path()).expect("read dir").count(), 1);
        // An empty store writes an empty file — deleting the last
        // comment persists the deletion, not a stale file.
        assert!(save(&path, &[], &[]));
        assert!(
            load(&path).0.is_empty(),
            "the deletion persisted, not a stale file"
        );
    }

    #[test]
    fn the_github_id_and_the_pending_deletions_ride_the_file() {
        // A published comment's GitHub ID and the deletions GitHub may
        // still carry stand beside the comments across a round trip —
        // the deletion queue survives a crash between the deletion and
        // the publish that empties it.
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("comments.json");
        let mut published = comment("f.txt", DiffSide::Modified, 10, 10, "check this");
        published.published = true;
        published.github_id = Some(4242);
        let comments = vec![published];
        // The deletion carries its face and line content too — what a
        // restoration rebuilds the comment from.
        let mut deletion = pending("g.txt", DiffSide::Original, 3, 3, "gone from here");
        deletion.line_content = "line three".to_owned();
        deletion.author = "Serhiy S.".to_owned();
        deletion.avatar_url = Some("https://avatars.githubusercontent.com/u/1?v=4".to_owned());
        let deletions = vec![deletion];
        assert!(save(&path, &comments, &deletions), "the write happens");
        let raw = fs::read_to_string(&path).expect("read");
        assert!(raw.contains("4242"), "the GitHub ID is on disk: {raw}");
        assert!(
            raw.contains("gone from here"),
            "the deletion queue is on disk: {raw}"
        );
        assert_eq!(
            load(&path),
            (comments, deletions),
            "both read back verbatim"
        );
    }

    #[test]
    fn a_file_written_before_the_deletion_queue_reads_back() {
        // The deletion queue joined the file additively: a file written
        // before it — no such key — reads back with none standing in,
        // never rejected.
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("comments.json");
        fs::write(
            &path,
            r#"{"comments":[{"path":"f.txt","side":"modified","start":1,"end":1,"text":"old","line_content":"line 1","published":true}]}"#,
        )
        .expect("writes");
        let (comments, deletions) = load(&path);
        assert_eq!(comments.len(), 1, "the old entry survives the shape");
        assert!(comments[0].published);
        assert_eq!(comments[0].github_id, None, "no ID stands by default");
        assert!(deletions.is_empty(), "no deletion queue stands by default");
    }

    #[test]
    fn a_file_written_before_the_author_fields_reads_back() {
        // The v2 shape grew the author, avatar, and published fields
        // additively: a file written before them — no such keys — reads
        // back with the defaults standing in, never rejected.
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("comments.json");
        fs::write(
            &path,
            r#"{"comments":[{"path":"f.txt","side":"modified","start":1,"end":1,"text":"old","line_content":"line 1"}]}"#,
        )
        .expect("writes");
        let (loaded, _deletions) = load(&path);
        assert_eq!(loaded.len(), 1, "the old entry survives the shape");
        assert_eq!(loaded[0].text, "old");
        assert_eq!(loaded[0].author, "", "no author stands by default");
        assert_eq!(loaded[0].avatar_url, None);
        assert!(!loaded[0].published, "unpublished by default");
    }

    #[test]
    fn a_retired_web_endpoint_avatar_stamp_is_discarded_on_load() {
        // A comment stamped with the retired `<login>.png` form — the
        // URL the reviewer's fallback used to build — stops asking for
        // it on load: the API's avatar stands in its place, and the
        // request is not one the app makes any more. An API-reported
        // avatar rides through untouched.
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("comments.json");
        fs::write(
            &path,
            r#"{"comments":[
                {"path":"old.txt","side":"modified","start":1,"end":1,"text":"old","line_content":"line 1","author":"s3rius","avatar_url":"https://github.com/s3rius.png?size=40"},
                {"path":"new.txt","side":"modified","start":2,"end":2,"text":"new","line_content":"line 2","author":"s3rius","avatar_url":"https://avatars.githubusercontent.com/u/1?v=4"}
            ]}"#,
        )
        .expect("writes");
        let (loaded, _deletions) = load(&path);
        assert_eq!(loaded.len(), 2, "both entries survive the shape");
        assert_eq!(loaded[0].avatar_url, None, "the retired stamp is discarded");
        assert_eq!(
            loaded[1].avatar_url.as_deref(),
            Some("https://avatars.githubusercontent.com/u/1?v=4"),
            "the API's avatar rides through"
        );
    }

    #[test]
    fn a_missing_or_broken_file_reads_empty() {
        let dir = tempfile::tempdir().expect("tempdir");
        assert!(
            load(&dir.path().join("nosuch.json")).0.is_empty(),
            "a missing file is an empty review"
        );
        let broken = dir.path().join("broken.json");
        fs::write(&broken, "{ not json").expect("writes");
        assert!(
            load(&broken).0.is_empty(),
            "a broken file warns and reads empty"
        );
        let future = dir.path().join("future.json");
        fs::write(
            &future,
            r#"{"comments":[{"path":"f","side":"third","start":1,"end":1,"text":"t","line_content":"x"}]}"#,
        )
        .expect("writes");
        assert!(
            load(&future).0.is_empty(),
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
