//! The reviews cache: the last fetched reviews of each pull request —
//! one file under the cache directory per (repository, request),
//! named by the hash of the repo's path and the request's number.
//! Opening a review stands the stored reviews up at once and the
//! session's fetch replaces it when it lands: a cache remembers, it
//! does not police — a fetch that fails leaves the stored answer
//! standing, and the pane renders it until a fresh one arrives.
//!
//! The conversation's own cache is [`crate::discussion_cache`]'s —
//! reviews ride their own directory, their own fetch's answer: the two
//! reads fail on their own, and neither stands in the other's way.
//!
//! Every read and write is best-effort, the pull-request cache's rule:
//! a missing, unreadable, or corrupt file is an empty cache, and a
//! failed write is a logged miss of an optimization — neither ever
//! fails a review's open. No cap stands over the files: each one is a
//! request's last answer, small enough that the requests a reviewer
//! opens bound the directory on their own.

use std::{
    fmt::Write as _,
    fs,
    io::Write as _,
    path::{Path, PathBuf},
};

use rediff_core::github::PullRequestReview;
use serde::{Deserialize, Serialize};
use sha2::{Digest as _, Sha256};

/// One request's last fetched reviews — the file under the cache
/// directory, named by the repo's hash and the request's number.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct CachedReviews {
    repo: PathBuf,
    number: u64,
    reviews: Vec<PullRequestReview>,
}

/// The cache directory: `reviews` under the store directory, `None`
/// where the platform offers no cache directory — caching off, every
/// open fetches.
#[must_use]
pub fn default_dir() -> Option<PathBuf> {
    crate::recent::store_dir().map(|dir| dir.join("reviews"))
}

/// The stored reviews for `repo`'s request `number`, `None` when the
/// cache holds nothing for it: no file, or a file that no longer
/// reads. One request's read touches its own file — never another's.
#[must_use]
pub fn lookup(dir: Option<&Path>, repo: &Path, number: u64) -> Option<Vec<PullRequestReview>> {
    let dir = dir?;
    let raw = fs::read_to_string(reviews_file(dir, repo, number)).ok()?;
    let cached: CachedReviews = serde_json::from_str(&raw).ok()?;
    // The file stands under the request's key; its content still names
    // the repo and the number — a mismatch is simply nothing standing.
    if cached.repo != identity(repo) || cached.number != number {
        return None;
    }
    Some(cached.reviews)
}

/// Store `reviews` as the reviews `repo`'s request `number` last
/// fetched, replacing the file the request already stood under — one
/// standing answer per request. Best effort — a failure is logged,
/// never raised.
pub fn store(dir: Option<&Path>, repo: &Path, number: u64, reviews: &[PullRequestReview]) {
    let Some(dir) = dir else {
        // No cache directory on this platform: caching is off.
        return;
    };
    write_json(
        &reviews_file(dir, repo, number),
        &CachedReviews {
            repo: identity(repo),
            number,
            reviews: reviews.to_vec(),
        },
        "reviews cache",
    );
}

/// The repo's identity: the canonicalized path where it can be read,
/// the path as it stands where it cannot — the same rule the
/// discussion cache follows, so a symlinked repo never stands under
/// two keys.
fn identity(repo: &Path) -> PathBuf {
    repo.canonicalize().unwrap_or_else(|_| repo.to_path_buf())
}

/// The request's file under the cache directory: the repo's hash
/// followed by the request's number — two requests never share a
/// cache file.
fn reviews_file(dir: &Path, repo: &Path, number: u64) -> PathBuf {
    let key = hex(&Sha256::digest(
        identity(repo).display().to_string().as_bytes(),
    ));
    dir.join(format!("{key}-{number}.json"))
}

/// A digest spelled in hex — the spelling the git digests carry.
fn hex(bytes: &[u8]) -> String {
    bytes
        .iter()
        .fold(String::with_capacity(bytes.len() * 2), |mut hex, byte| {
            let _ = write!(hex, "{byte:02x}");
            hex
        })
}

/// The atomic write: a temp file in the cache's directory renamed over
/// the target, so an interrupted write never leaves a half cache.
/// Every failure is logged — the cache is an optimization, never a
/// requirement.
fn write_json(path: &Path, value: &impl Serialize, what: &str) {
    let raw = match serde_json::to_string(value) {
        Ok(raw) => raw,
        Err(err) => {
            tracing::warn!("the {what} could not be serialized: {err}");
            return;
        }
    };
    let Some(dir) = path.parent() else {
        tracing::warn!("cannot determine the directory of {}", path.display());
        return;
    };
    if let Err(err) = fs::create_dir_all(dir) {
        tracing::warn!("the {what} directory could not be created: {err}",);
        return;
    }
    let mut tmp = match tempfile::NamedTempFile::new_in(dir) {
        Ok(tmp) => tmp,
        Err(err) => {
            tracing::warn!(
                "the {what} temp file could not be created in {}: {err}",
                dir.display()
            );
            return;
        }
    };
    if let Err(err) = tmp.write_all(raw.as_bytes()) {
        tracing::warn!("the {what} temp file could not be written: {err}");
        return;
    }
    if let Err(err) = fs::rename(tmp.path(), path) {
        tracing::warn!("the {what} file could not be replaced: {err}");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn reviews() -> Vec<PullRequestReview> {
        vec![PullRequestReview {
            id: 80,
            author: "octo".to_owned(),
            avatar_url: None,
            state: rediff_core::github::ReviewState::Approved,
            body: "Looks good to me.".to_owned(),
            submitted_at: Some("2026-12-01T10:00:00Z".to_owned()),
            comments: vec![rediff_core::github::ReviewThreadComment {
                id: 7,
                author: "Copilot".to_owned(),
                avatar_url: None,
                body: "Here.".to_owned(),
                created_at: "2026-12-22T23:15:37Z".to_owned(),
                path: "src/main.rs".to_owned(),
                line: Some(42),
                side: rediff_core::github::ReviewCommentSide::Modified,
            }],
        }]
    }

    /// A stored answer stands up at the next read — the round trip the
    /// review's open rides on.
    #[test]
    fn the_stored_answer_stands_up_at_the_next_read() {
        let dir = tempfile::tempdir().expect("tempdir");
        let repo = crate::testutil::repo_with_branches();
        let answer = reviews();
        store(Some(dir.path()), repo.path(), 12, &answer);
        assert_eq!(
            lookup(Some(dir.path()), repo.path(), 12),
            Some(answer),
            "the stored reviews stand up"
        );
    }

    /// A request the cache never held stands nothing — and neither
    /// does a file that no longer reads.
    #[test]
    fn a_miss_and_a_corrupt_file_stand_nothing() {
        let dir = tempfile::tempdir().expect("tempdir");
        let repo = crate::testutil::repo_with_branches();
        assert!(lookup(Some(dir.path()), repo.path(), 12).is_none());
        store(Some(dir.path()), repo.path(), 12, &reviews());
        // The corrupt file: unreadable JSON stands nothing.
        let file = reviews_file(dir.path(), repo.path(), 13);
        fs::write(&file, "not json").expect("writes");
        assert!(lookup(Some(dir.path()), repo.path(), 13).is_none());
    }

    /// A file standing under another repo's key is nothing for this
    /// one — the content's own naming confirms it.
    #[test]
    fn anothers_answer_is_nothing_for_this_request() {
        let dir = tempfile::tempdir().expect("tempdir");
        let repo = crate::testutil::repo_with_branches();
        let other = tempfile::tempdir().expect("tempdir");
        store(Some(dir.path()), other.path(), 12, &reviews());
        assert!(
            lookup(Some(dir.path()), repo.path(), 12).is_none(),
            "another repository's file stands nothing for this one"
        );
    }
}
