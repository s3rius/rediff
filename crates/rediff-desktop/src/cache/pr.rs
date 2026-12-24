//! The pull-request cache: the last fetched open-PR list of each
//! repository — one file under the cache directory per repository,
//! named by the hash of its path. Entering a project stands the stored
//! list up at once and refreshes it in the background: the fresh answer
//! replaces the file, a fetch that cannot run (no origin, no sign-in)
//! leaves it be — a cache remembers, it does not police.
//!
//! Reading one project loads one file — a single monolith holding every
//! repository's list would be big to parse and grow with every project
//! the app ever enters. The index (`index.json`) holds every cached
//! repository, oldest stored first, capped at [`MAX_CACHED_REPOS`]:
//! past the cap the oldest fall off, and the sweep takes their files
//! with them. Every read and write is best-effort, the cache module's
//! rule — neither ever fails the project open.

use std::{
    collections::HashSet,
    path::{Path, PathBuf},
};

use rediff_core::github::PullRequest;
use serde::{Deserialize, Serialize};

use crate::cache;

/// How many repositories the cache holds. The oldest stored entry falls
/// off when the cap is passed — a cache, never a history.
const MAX_CACHED_REPOS: usize = 16;

/// The index's on-disk shape: every cached repository, oldest stored
/// first — the order the cap falls from.
#[derive(Debug, Default, Serialize, Deserialize)]
pub struct RepoIndex {
    pub repos: Vec<PathBuf>,
}

/// One repository's last fetched open-PR list — the file under the
/// cache directory, named by the hash of the repo's path.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CachedPullRequests {
    pub repo: PathBuf,
    pub pulls: Vec<PullRequest>,
}

/// The cache directory: `pull_requests` under the store directory,
/// `None` where the platform offers no cache directory — caching off,
/// every entry fetches.
#[must_use]
pub fn default_dir() -> Option<PathBuf> {
    cache::default_dir("pull_requests")
}

/// Remove the old layout's single cache file — `pull_requests.json`
/// under the store directory, the monolith this cache replaced. It would
/// stand beside the per-repository caches forever, holding every
/// repository's list it used to.
pub fn remove_legacy() {
    if let Some(dir) = crate::recent::store_dir() {
        cache::remove_legacy_at(&dir.join("pull_requests.json"), "pull-request cache");
    }
}

/// The stored list for `repo`, `None` when the cache holds nothing for
/// it: no file, no entry, or a file that no longer reads. One
/// repository's read touches its own file — never another's.
#[must_use]
pub fn lookup(dir: Option<&Path>, repo: &Path) -> Option<Vec<PullRequest>> {
    let dir = dir?;
    let cached: CachedPullRequests = cache::read_json(&cache::flat_file(dir, repo))?;
    // The file stands under the repo's key; its content still names the
    // repo — a mismatch is simply nothing standing.
    if cached.repo != cache::identity(repo) {
        return None;
    }
    Some(cached.pulls)
}

/// Store `pulls` as the list `repo` last fetched, replacing the file the
/// repo already stood under — one standing list per repository. The
/// index keeps at most [`MAX_CACHED_REPOS`] repositories: the oldest
/// stored fall off, and the sweep takes their files with them. Best
/// effort — a failure is logged, never raised.
pub fn store(dir: Option<&Path>, repo: &Path, pulls: &[PullRequest]) {
    let Some(dir) = dir else {
        // No cache directory on this platform: caching is off.
        return;
    };
    let repo = cache::identity(repo);
    cache::write_json(
        &cache::flat_file(dir, &repo),
        &CachedPullRequests {
            repo: repo.clone(),
            pulls: pulls.to_vec(),
        },
        "pull-request cache",
    );
    // The index: this repo's entry moves to the newest end — the front
    // of the list is the oldest stored.
    let mut index: RepoIndex = cache::load_index(dir).unwrap_or_default();
    cache::touch(&mut index.repos, repo.clone(), MAX_CACHED_REPOS, |r| {
        r == &repo
    });
    cache::write_index(dir, &index, "pull-request cache");
    // The sweep: every file the index no longer stands behind falls —
    // the cap's evictees and orphans alike.
    let known: HashSet<String> = index.repos.iter().map(|r| cache::repo_key(r)).collect();
    cache::sweep_flat(dir, &known, "pull-request cache");
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    fn pr(number: u64, title: &str) -> PullRequest {
        PullRequest {
            number,
            title: title.to_owned(),
            author: "someone".to_owned(),
            head_repo: None,
            head_ref: format!("pr-{number}"),
            base_ref: "main".to_owned(),
            fork: false,
            head_sha: None,
            updated_at: String::new(),
            review_decision: None,
        }
    }

    fn pulls() -> Vec<PullRequest> {
        vec![pr(12, "Add a thing"), pr(7, "Fix")]
    }

    /// The index as it stands in the file.
    fn index_at(dir: &Path) -> RepoIndex {
        cache::read_json(&cache::index_path(dir)).expect("the index reads")
    }

    #[test]
    fn a_stored_list_comes_back_for_its_repo() {
        let dir = tempfile::tempdir().expect("tempdir");
        let cache_dir = dir.path();
        let repo = Path::new("/repos/alpha");

        assert!(
            lookup(Some(cache_dir), repo).is_none(),
            "nothing stands yet"
        );
        store(Some(cache_dir), repo, &pulls());

        assert_eq!(lookup(Some(cache_dir), repo), Some(pulls()));
        // One file per repository: the repo's own, under its hashed
        // name — another project's list never loads for this one.
        assert!(cache::flat_file(cache_dir, repo).exists());
        assert!(lookup(Some(cache_dir), Path::new("/repos/beta")).is_none());
    }

    #[test]
    fn storing_replaces_the_repos_own_file() {
        let dir = tempfile::tempdir().expect("tempdir");
        let cache_dir = dir.path();
        let repo = Path::new("/repos/alpha");
        store(Some(cache_dir), repo, &pulls());

        store(Some(cache_dir), repo, &pulls()[..1]);

        assert_eq!(lookup(Some(cache_dir), repo), Some(pulls()[..1].to_vec()));
        assert_eq!(
            index_at(cache_dir).repos.len(),
            1,
            "one standing list per repo"
        );
    }

    #[test]
    fn the_cap_drops_the_oldest_repos() {
        let dir = tempfile::tempdir().expect("tempdir");
        let cache_dir = dir.path();
        for index in 0..=MAX_CACHED_REPOS {
            store(
                Some(cache_dir),
                Path::new(&format!("/repos/{index}")),
                &pulls(),
            );
        }

        assert_eq!(
            index_at(cache_dir).repos.len(),
            MAX_CACHED_REPOS,
            "the cap holds"
        );
        assert!(
            !cache::flat_file(cache_dir, Path::new("/repos/0")).exists(),
            "the oldest fell off"
        );
        assert!(
            cache::flat_file(cache_dir, Path::new(&format!("/repos/{MAX_CACHED_REPOS}"))).exists(),
            "the newest stands"
        );
    }

    #[test]
    fn a_corrupt_index_reads_empty_and_the_sweep_takes_what_it_no_longer_names() {
        let dir = tempfile::tempdir().expect("tempdir");
        let cache_dir = dir.path();
        let alpha = Path::new("/repos/alpha");
        let beta = Path::new("/repos/beta");

        store(Some(cache_dir), alpha, &pulls());
        store(Some(cache_dir), beta, &pulls());
        fs::write(cache::index_path(cache_dir), "{ not json").expect("writes");

        // The index reads empty; the next store stands a fresh one and
        // the sweep takes every file the fresh index does not name.
        store(Some(cache_dir), alpha, &pulls());

        assert!(lookup(Some(cache_dir), alpha).is_some());
        assert!(
            !cache::flat_file(cache_dir, beta).exists(),
            "the unnamed repo fell"
        );
    }

    #[test]
    fn no_cache_directory_means_caching_off() {
        let dir = tempfile::tempdir().expect("tempdir");
        let repo = Path::new("/repos/alpha");
        // Nothing to write to: the store is a no-op, the lookup empty —
        // neither panics, and the fetch path stands without a cache.
        store(None, repo, &pulls());
        assert!(lookup(None, repo).is_none());
        assert_eq!(fs::read_dir(dir.path()).expect("reads").count(), 0);
    }
}
