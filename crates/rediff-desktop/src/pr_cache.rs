//! The pull-request cache: the last fetched open-PR list of each
//! repository, under the store directory — the recents' and the splits'
//! own. Entering a project stands the stored list up at once and
//! refreshes it in the background: the fresh answer replaces the entry,
//! a fetch that cannot run (no origin, no token) leaves it be — a cache
//! remembers, it does not police.
//!
//! One file under the store directory holds every project's entries,
//! oldest stored first, capped at [`MAX_CACHED_REPOS`]: past the cap the
//! oldest fall off. Every read and write is best-effort: a missing,
//! unreadable, or corrupt file is an empty cache, and a failed write is
//! a logged miss of an optimization — neither ever fails the project
//! open.

use std::{
    fs,
    io::Write as _,
    path::{Path, PathBuf},
};

use rediff_core::github::PullRequest;
use serde::{Deserialize, Serialize};

/// How many repositories the cache holds. The oldest stored entry falls
/// off when the cap is passed — a cache, never a history.
const MAX_CACHED_REPOS: usize = 16;

/// The on-disk shape: every entry, oldest stored first.
#[derive(Debug, Default, Serialize, Deserialize)]
pub struct PrCacheFile {
    pub entries: Vec<CachedPullRequests>,
}

/// One repository's last fetched open-PR list.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CachedPullRequests {
    pub repo: PathBuf,
    pub pulls: Vec<PullRequest>,
}

/// The cache file: `pull_requests.json` under the store directory,
/// `None` where the platform offers no cache directory — caching off,
/// every entry fetches.
#[must_use]
pub fn default_path() -> Option<PathBuf> {
    crate::recent::store_dir().map(|dir| dir.join("pull_requests.json"))
}

/// The stored list for `repo`, `None` when the cache holds nothing for
/// it: no file, no entry, or a file that no longer reads.
#[must_use]
pub fn lookup(path: Option<&Path>, repo: &Path) -> Option<Vec<PullRequest>> {
    let entries = load(path)?;
    entries
        .into_iter()
        .find(|entry| entry.repo == repo)
        .map(|entry| entry.pulls)
}

/// Store `pulls` as the list `repo` last fetched, replacing any entry
/// the repo already held. The file keeps at most [`MAX_CACHED_REPOS`]
/// entries: the oldest stored fall off. Best effort — a failure is
/// logged, never raised.
pub fn store(path: Option<&Path>, repo: &Path, pulls: &[PullRequest]) {
    let Some(path) = path else {
        // No cache directory on this platform: caching is off.
        return;
    };
    let mut entries = load(Some(path)).unwrap_or_default();
    // The repo's own entry is replaced, not appended beside it: one
    // standing list per repository.
    entries.retain(|entry| entry.repo != repo);
    entries.push(CachedPullRequests {
        repo: repo.to_path_buf(),
        pulls: pulls.to_vec(),
    });
    // The cap: the front of the list is the oldest stored.
    if entries.len() > MAX_CACHED_REPOS {
        entries.drain(..entries.len() - MAX_CACHED_REPOS);
    }
    write_file(path, &PrCacheFile { entries });
}

/// The stored entries, `None` when no file stands or none reads: a
/// missing, unreadable, or corrupt file is simply an empty cache.
fn load(path: Option<&Path>) -> Option<Vec<CachedPullRequests>> {
    let raw = fs::read_to_string(path?).ok()?;
    serde_json::from_str::<PrCacheFile>(&raw)
        .map(|file| file.entries)
        .ok()
}

/// The atomic write: a temp file in the cache's directory renamed over
/// the target, so an interrupted write never leaves a half cache. Every
/// failure is logged — the cache is an optimization, never a
/// requirement.
fn write_file(path: &Path, file: &PrCacheFile) {
    let raw = match serde_json::to_string(file) {
        Ok(raw) => raw,
        Err(err) => {
            tracing::warn!("the pull-request cache could not be serialized: {err}");
            return;
        }
    };
    let Some(dir) = path.parent() else {
        tracing::warn!("cannot determine the directory of {}", path.display());
        return;
    };
    if let Err(err) = fs::create_dir_all(dir) {
        tracing::warn!("the pull-request cache directory could not be created: {err}");
        return;
    }
    let mut tmp = match tempfile::NamedTempFile::new_in(dir) {
        Ok(tmp) => tmp,
        Err(err) => {
            tracing::warn!(
                "the pull-request cache temp file could not be created in {}: {err}",
                dir.display()
            );
            return;
        }
    };
    if let Err(err) = tmp.write_all(raw.as_bytes()) {
        tracing::warn!("the pull-request cache temp file could not be written: {err}");
        return;
    }
    if let Err(err) = fs::rename(tmp.path(), path) {
        tracing::warn!("the pull-request cache file could not be replaced: {err}");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pr(number: u64, title: &str) -> PullRequest {
        PullRequest {
            number,
            title: title.to_owned(),
            author: "someone".to_owned(),
            head_repo: None,
            head_ref: format!("pr-{number}"),
            base_ref: "main".to_owned(),
            fork: false,
        }
    }

    fn pulls() -> Vec<PullRequest> {
        vec![pr(12, "Add a thing"), pr(7, "Fix")]
    }

    /// The entries as they stand in the file.
    fn entries_at(path: &Path) -> Vec<CachedPullRequests> {
        let raw = fs::read_to_string(path).expect("the file reads");
        serde_json::from_str::<PrCacheFile>(&raw)
            .expect("the file parses")
            .entries
    }

    #[test]
    fn a_stored_list_comes_back_for_its_repo() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("pull_requests.json");
        let repo = Path::new("/repos/alpha");

        assert!(lookup(Some(&path), repo).is_none(), "nothing stands yet");
        store(Some(&path), repo, &pulls());

        assert_eq!(lookup(Some(&path), repo), Some(pulls()));
        // Another repository's list does not come back for this one.
        assert!(lookup(Some(&path), Path::new("/repos/beta")).is_none());
    }

    #[test]
    fn storing_replaces_the_repos_own_entry() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("pull_requests.json");
        let repo = Path::new("/repos/alpha");
        store(Some(&path), repo, &pulls());

        store(Some(&path), repo, &pulls()[..1]);

        assert_eq!(lookup(Some(&path), repo), Some(pulls()[..1].to_vec()));
        assert_eq!(entries_at(&path).len(), 1, "one standing list per repo");
    }

    #[test]
    fn the_cap_drops_the_oldest_repos() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("pull_requests.json");
        for index in 0..=MAX_CACHED_REPOS {
            store(Some(&path), Path::new(&format!("/repos/{index}")), &pulls());
        }

        let entries = entries_at(&path);
        assert_eq!(entries.len(), MAX_CACHED_REPOS, "the cap holds");
        assert!(
            lookup(Some(&path), Path::new("/repos/0")).is_none(),
            "the oldest fell off"
        );
        assert!(
            lookup(
                Some(&path),
                Path::new(&format!("/repos/{MAX_CACHED_REPOS}"))
            )
            .is_some(),
            "the newest stands"
        );
    }

    #[test]
    fn a_missing_or_corrupt_file_is_an_empty_cache() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("pull_requests.json");
        assert!(lookup(Some(&path), Path::new("/repos/alpha")).is_none());

        fs::write(&path, "not json at all").expect("writes");
        assert!(
            lookup(Some(&path), Path::new("/repos/alpha")).is_none(),
            "a corrupt file is simply empty"
        );
        // And a store over the corrupt file stands again.
        store(Some(&path), Path::new("/repos/alpha"), &pulls());
        assert!(lookup(Some(&path), Path::new("/repos/alpha")).is_some());
    }

    #[test]
    fn no_cache_directory_means_caching_off() {
        let repo = Path::new("/repos/alpha");
        // Nothing to write to: the store is a no-op, the lookup empty —
        // neither panics, and the fetch path stands without a cache.
        store(None, repo, &pulls());
        assert!(lookup(None, repo).is_none());
    }
}
