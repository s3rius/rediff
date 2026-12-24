//! The threads cache: the last fetched review threads of each pull
//! request — one file under the cache directory per (repository,
//! request), named by the hash of the repo's path and the request's
//! number. Opening a review stands the stored threads up at once and the
//! poll's fetch replaces it when it lands: a cache remembers, it does
//! not police — a fetch that fails leaves the stored answer standing,
//! and the screen renders it until a fresh one arrives.
//!
//! The reviews' own cache is [`super::reviews`]'s — threads ride their
//! own directory, their own fetch's answer: the two reads fail on their
//! own, and neither stands in the other's way.
//!
//! Every read and write is best-effort, the cache module's rule. No cap
//! stands over the files: each one is a request's last answer, small
//! enough that the requests a reviewer opens bound the directory on
//! their own.

use std::path::{Path, PathBuf};

use rediff_core::github::ReviewThread;
use serde::{Deserialize, Serialize};

use crate::cache;

/// One request's last fetched threads — the file under the cache
/// directory, named by the repo's hash and the request's number.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct CachedThreads {
    repo: PathBuf,
    number: u64,
    threads: Vec<ReviewThread>,
}

/// The cache directory: `threads` under the store directory, `None`
/// where the platform offers no cache directory — caching off, every
/// poll fetches.
#[must_use]
pub fn default_dir() -> Option<PathBuf> {
    cache::default_dir("threads")
}

/// The stored threads for `repo`'s request `number`, `None` when the
/// cache holds nothing for it: no file, or a file that no longer reads.
/// One request's read touches its own file — never another's.
#[must_use]
pub fn lookup(dir: Option<&Path>, repo: &Path, number: u64) -> Option<Vec<ReviewThread>> {
    let dir = dir?;
    let cached: CachedThreads = cache::read_json(&cache::keyed_file(dir, repo, number))?;
    // The file stands under the request's key; its content still names
    // the repo and the number — a mismatch is simply nothing standing.
    if cached.repo != cache::identity(repo) || cached.number != number {
        return None;
    }
    Some(cached.threads)
}

/// Store `threads` as the threads `repo`'s request `number` last
/// fetched, replacing the file the request already stood under — one
/// standing answer per request. Best effort — a failure is logged,
/// never raised.
pub fn store(dir: Option<&Path>, repo: &Path, number: u64, threads: &[ReviewThread]) {
    let Some(dir) = dir else {
        // No cache directory on this platform: caching is off.
        return;
    };
    cache::write_json(
        &cache::keyed_file(dir, repo, number),
        &CachedThreads {
            repo: cache::identity(repo),
            number,
            threads: threads.to_vec(),
        },
        "threads cache",
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    fn threads() -> Vec<ReviewThread> {
        vec![ReviewThread {
            node_id: "THREAD_1".to_owned(),
            resolved: false,
            comments: vec![rediff_core::github::ThreadComment {
                database_id: 101,
                node_id: "COMMENT_101".to_owned(),
                author: "octo".to_owned(),
                avatar_url: None,
                body: "Root here.".to_owned(),
                created_at: "2026-12-24T10:00:00Z".to_owned(),
                path: "src/main.rs".to_owned(),
                line: Some(42),
                side: rediff_core::github::ReviewCommentSide::Modified,
                reply_to: None,
            }],
        }]
    }

    /// A stored answer stands up at the next read — the round trip the
    /// review's open rides on.
    #[test]
    fn the_stored_answer_stands_up_at_the_next_read() {
        let dir = tempfile::tempdir().expect("tempdir");
        let repo = crate::testutil::repo_with_branches();
        let answer = threads();
        store(Some(dir.path()), repo.path(), 12, &answer);
        assert_eq!(
            lookup(Some(dir.path()), repo.path(), 12),
            Some(answer),
            "the stored threads stand up"
        );
    }

    /// A file standing under another repo's key is nothing for this
    /// one — the content's own naming confirms it.
    #[test]
    fn anothers_answer_is_nothing_for_this_request() {
        let dir = tempfile::tempdir().expect("tempdir");
        let repo = crate::testutil::repo_with_branches();
        let other = tempfile::tempdir().expect("tempdir");
        store(Some(dir.path()), other.path(), 12, &threads());
        assert!(
            lookup(Some(dir.path()), repo.path(), 12).is_none(),
            "another repository's file stands nothing for this one"
        );
    }

    /// A request the cache never held stands nothing — and neither does
    /// a file standing under another request's number.
    #[test]
    fn an_unheld_request_and_another_numbers_file_stand_nothing() {
        let dir = tempfile::tempdir().expect("tempdir");
        let repo = crate::testutil::repo_with_branches();
        assert!(lookup(Some(dir.path()), repo.path(), 12).is_none());
        store(Some(dir.path()), repo.path(), 12, &threads());
        assert!(
            lookup(Some(dir.path()), repo.path(), 13).is_none(),
            "another request's file is nothing for this one"
        );
    }

    /// No cache directory on this platform: caching is off — the store
    /// is a no-op, the lookup empty, neither fails the poll.
    #[test]
    fn no_cache_directory_turns_the_cache_off() {
        let repo = crate::testutil::repo_with_branches();
        store(None, repo.path(), 12, &threads());
        assert!(lookup(None, repo.path(), 12).is_none());
    }
}
