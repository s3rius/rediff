//! The discussion cache: the last fetched conversation of each pull
//! request — one file under the cache directory per (repository,
//! request), named by the hash of the repo's path and the request's
//! number. Opening a review stands the stored conversation up at once
//! and the session's fetch replaces it when it lands: a cache
//! remembers, it does not police — a fetch that fails leaves the
//! stored answer standing, and the pane renders it until a fresh one
//! arrives.
//!
//! Every read and write is best-effort, the pull-request cache's rule:
//! a missing, unreadable, or corrupt file is an empty cache, and a
//! failed write is a logged miss of an optimization — neither ever
//! fails a review's open. No cap stands over the files: each one is a
//! conversation's last answer, small enough that the requests a
//! reviewer opens bound the directory on their own.

use std::{
    fmt::Write as _,
    fs,
    io::Write as _,
    path::{Path, PathBuf},
};

use rediff_core::github::PullRequestDiscussion;
use serde::{Deserialize, Serialize};
use sha2::{Digest as _, Sha256};

/// One request's last fetched conversation — the file under the cache
/// directory, named by the repo's hash and the request's number.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct CachedDiscussion {
    repo: PathBuf,
    number: u64,
    discussion: PullRequestDiscussion,
}

/// The cache directory: `discussions` under the store directory,
/// `None` where the platform offers no cache directory — caching off,
/// every open fetches.
#[must_use]
pub fn default_dir() -> Option<PathBuf> {
    crate::recent::store_dir().map(|dir| dir.join("discussions"))
}

/// The stored conversation for `repo`'s request `number`, `None` when
/// the cache holds nothing for it: no file, or a file that no longer
/// reads. One request's read touches its own file — never another's.
#[must_use]
pub fn lookup(dir: Option<&Path>, repo: &Path, number: u64) -> Option<PullRequestDiscussion> {
    let dir = dir?;
    let raw = fs::read_to_string(discussion_file(dir, repo, number)).ok()?;
    let cached: CachedDiscussion = serde_json::from_str(&raw).ok()?;
    // The file stands under the request's key; its content still names
    // the repo and the number — a mismatch is simply nothing standing.
    if cached.repo != identity(repo) || cached.number != number {
        return None;
    }
    Some(cached.discussion)
}

/// Store `discussion` as the conversation `repo`'s request `number`
/// last fetched, replacing the file the request already stood under —
/// one standing answer per request. Best effort — a failure is logged,
/// never raised.
pub fn store(dir: Option<&Path>, repo: &Path, number: u64, discussion: &PullRequestDiscussion) {
    let Some(dir) = dir else {
        // No cache directory on this platform: caching is off.
        return;
    };
    write_json(
        &discussion_file(dir, repo, number),
        &CachedDiscussion {
            repo: identity(repo),
            number,
            discussion: discussion.clone(),
        },
        "discussion cache",
    );
}

/// The repo's identity: the canonicalized path where it can be read,
/// the path as it stands where it cannot — the same rule the
/// pull-request cache follows, so a symlinked repo never stands under
/// two keys.
fn identity(repo: &Path) -> PathBuf {
    repo.canonicalize().unwrap_or_else(|_| repo.to_path_buf())
}

/// The request's file under the cache directory: the repo's hash
/// followed by the request's number — two requests never share a
/// cache file.
fn discussion_file(dir: &Path, repo: &Path, number: u64) -> PathBuf {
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

    fn discussion(body: &str) -> PullRequestDiscussion {
        PullRequestDiscussion {
            body: body.to_owned(),
            author: "octo".to_owned(),
            author_avatar: None,
            created_at: "2026-12-01T10:00:00Z".to_owned(),
            comments: vec![rediff_core::github::PullRequestComment {
                id: 7,
                author: "Copilot".to_owned(),
                avatar_url: None,
                body: "Summary.".to_owned(),
                created_at: "2026-12-22T23:15:37Z".to_owned(),
            }],
        }
    }

    /// A stored answer stands up at the next read — the round trip the
    /// review's open rides on.
    #[test]
    fn the_stored_answer_stands_up_at_the_next_read() {
        let dir = tempfile::tempdir().expect("tempdir");
        let repo = crate::testutil::repo_with_branches();
        let answer = discussion("Fixes the thing.");
        store(Some(dir.path()), repo.path(), 12, &answer);
        assert_eq!(
            lookup(Some(dir.path()), repo.path(), 12),
            Some(answer),
            "the stored conversation stands up"
        );
    }

    /// A request the cache never held stands nothing — and neither
    /// does a file that no longer reads.
    #[test]
    fn a_miss_and_a_corrupt_file_stand_nothing() {
        let dir = tempfile::tempdir().expect("tempdir");
        let repo = crate::testutil::repo_with_branches();
        assert!(lookup(Some(dir.path()), repo.path(), 12).is_none());
        store(
            Some(dir.path()),
            repo.path(),
            12,
            &discussion("Fixes the thing."),
        );
        // The corrupt file: unreadable JSON stands nothing.
        let file = discussion_file(dir.path(), repo.path(), 13);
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
        store(
            Some(dir.path()),
            other.path(),
            12,
            &discussion("Fixes the thing."),
        );
        assert!(
            lookup(Some(dir.path()), repo.path(), 12).is_none(),
            "another repository's file stands nothing for this one"
        );
    }

    /// Without a cache directory the cache stands down entirely: the
    /// store writes nothing, the lookup stands nothing.
    #[test]
    fn no_directory_stands_the_cache_down() {
        let repo = crate::testutil::repo_with_branches();
        store(None, repo.path(), 12, &discussion("Fixes the thing."));
        assert!(lookup(None, repo.path(), 12).is_none());
    }
}
