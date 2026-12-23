//! The pull-request cache: the last fetched open-PR list of each
//! repository — one file under the cache directory per repository,
//! named by the hash of its path. Entering a project stands the stored
//! list up at once and refreshes it in the background: the fresh
//! answer replaces the file, a fetch that cannot run (no origin, no
//! sign-in) leaves it be — a cache remembers, it does not police.
//!
//! Reading one project loads one file — a single monolith holding
//! every repository's list would be big to parse and grow with every
//! project the app ever enters. The index (`index.json`) holds every
//! cached repository, oldest stored first, capped at
//! [`MAX_CACHED_REPOS`]: past the cap the oldest fall off, and the
//! sweep takes their files with them. Every read and write is
//! best-effort: a missing, unreadable, or corrupt file is an empty
//! cache, and a failed write is a logged miss of an optimization —
//! neither ever fails the project open.

use std::{
    collections::HashSet,
    fmt::Write as _,
    fs,
    io::Write as _,
    path::{Path, PathBuf},
};

use rediff_core::github::PullRequest;
use serde::{Deserialize, Serialize};
use sha2::{Digest as _, Sha256};

/// How many repositories the cache holds. The oldest stored entry falls
/// off when the cap is passed — a cache, never a history.
const MAX_CACHED_REPOS: usize = 16;

/// The index file's name under the cache directory.
const INDEX_FILE: &str = "index.json";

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
    crate::recent::store_dir().map(|dir| dir.join("pull_requests"))
}

/// Remove the old layout's single cache file — `pull_requests.json`
/// under the store directory, the monolith this module replaced. It
/// would stand beside the per-repository caches forever, holding every
/// repository's list it used to. Best effort — a missing file is
/// nothing to remove.
pub fn remove_legacy() {
    let Some(path) = crate::recent::store_dir().map(|dir| dir.join("pull_requests.json")) else {
        // No cache directory on this platform: nothing ever stood.
        return;
    };
    match fs::remove_file(&path) {
        Ok(()) => tracing::info!("the legacy pull-request cache {} is gone", path.display()),
        // A missing file is the common case: nothing ever stood.
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
        Err(err) => {
            tracing::warn!(
                "the legacy pull-request cache {} could not be removed: {err}",
                path.display()
            );
        }
    }
}

/// The stored list for `repo`, `None` when the cache holds nothing for
/// it: no file, no entry, or a file that no longer reads. One
/// repository's read touches its own file — never another's.
#[must_use]
pub fn lookup(dir: Option<&Path>, repo: &Path) -> Option<Vec<PullRequest>> {
    let dir = dir?;
    let raw = fs::read_to_string(repo_file(dir, repo)).ok()?;
    let cached: CachedPullRequests = serde_json::from_str(&raw).ok()?;
    // The file stands under the repo's key; its content still names
    // the repo — a mismatch is simply nothing standing.
    if cached.repo != identity(repo) {
        return None;
    }
    Some(cached.pulls)
}

/// Store `pulls` as the list `repo` last fetched, replacing the file
/// the repo already stood under — one standing list per repository.
/// The index keeps at most [`MAX_CACHED_REPOS`] repositories: the
/// oldest stored fall off, and the sweep takes their files with them.
/// Best effort — a failure is logged, never raised.
pub fn store(dir: Option<&Path>, repo: &Path, pulls: &[PullRequest]) {
    let Some(dir) = dir else {
        // No cache directory on this platform: caching is off.
        return;
    };
    let repo = identity(repo);
    write_json(
        &repo_file(dir, &repo),
        &CachedPullRequests {
            repo: repo.clone(),
            pulls: pulls.to_vec(),
        },
        "pull-request cache",
    );
    // The index: this repo's entry moves to the newest end — the front
    // of the list is the oldest stored.
    let mut index = load_index(dir).unwrap_or_default();
    index.repos.retain(|r| r != &repo);
    index.repos.push(repo);
    if index.repos.len() > MAX_CACHED_REPOS {
        index.repos.drain(..index.repos.len() - MAX_CACHED_REPOS);
    }
    write_json(&index_path(dir), &index, "pull-request cache");
    // The sweep: every file the index no longer stands behind falls —
    // the cap's evictees and orphans alike.
    sweep(dir, &index);
}

/// The repo's identity: the canonicalized path where it can be read,
/// the path as it stands where it cannot — the same rule the split
/// cache follows, so a symlinked repo never stands under two keys.
fn identity(repo: &Path) -> PathBuf {
    repo.canonicalize().unwrap_or_else(|_| repo.to_path_buf())
}

/// The repo's file name: a sha256 in hex over its identity's display —
/// two projects never share a cache file.
fn repo_key(repo: &Path) -> String {
    hex(&Sha256::digest(
        identity(repo).display().to_string().as_bytes(),
    ))
}

/// The repo's list file under the cache directory.
fn repo_file(dir: &Path, repo: &Path) -> PathBuf {
    dir.join(format!("{}.json", repo_key(repo)))
}

/// The index file under the cache directory.
fn index_path(dir: &Path) -> PathBuf {
    dir.join(INDEX_FILE)
}

/// The index, `None` when no file stands or none reads: a missing,
/// unreadable, or corrupt file is simply an empty index — and the next
/// sweep takes every file the empty index no longer stands behind.
fn load_index(dir: &Path) -> Option<RepoIndex> {
    let raw = fs::read_to_string(index_path(dir)).ok()?;
    serde_json::from_str::<RepoIndex>(&raw).ok()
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

/// Take every file the index no longer stands behind: the repos the
/// cap pushed out and anything a corrupt index left unaccounted for.
/// The cache directory holds only what the index names. Best effort —
/// a failure is logged, never raised.
fn sweep(dir: &Path, index: &RepoIndex) {
    let known: HashSet<String> = index.repos.iter().map(|repo| repo_key(repo)).collect();
    let standing_index = index_path(dir);
    let Ok(entries) = fs::read_dir(dir) else {
        // No directory to sweep.
        return;
    };
    for entry in entries.filter_map(Result::ok) {
        let path = entry.path();
        // Only a repository file stands in the sweep: the index and
        // anything that is not a JSON file stays.
        if !path.is_file() || path == standing_index {
            continue;
        }
        if path.extension().is_none_or(|ext| ext != "json") {
            continue;
        }
        let Some(stem) = path
            .file_stem()
            .map(|stem| stem.to_string_lossy().into_owned())
        else {
            continue;
        };
        if known.contains(&stem) {
            continue;
        }
        if let Err(err) = fs::remove_file(&path) {
            tracing::warn!(
                "the pull-request cache could not sweep {}: {err}",
                path.display()
            );
        }
    }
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
        let raw = fs::read_to_string(index_path(dir)).expect("the index reads");
        serde_json::from_str::<RepoIndex>(&raw).expect("the index parses")
    }

    #[test]
    fn a_stored_list_comes_back_for_its_repo() {
        let dir = tempfile::tempdir().expect("tempdir");
        let cache = dir.path();
        let repo = Path::new("/repos/alpha");

        assert!(lookup(Some(cache), repo).is_none(), "nothing stands yet");
        store(Some(cache), repo, &pulls());

        assert_eq!(lookup(Some(cache), repo), Some(pulls()));
        // One file per repository: the repo's own, under its hashed
        // name — another project's list never loads for this one.
        assert!(repo_file(cache, repo).exists());
        assert!(lookup(Some(cache), Path::new("/repos/beta")).is_none());
    }

    #[test]
    fn storing_replaces_the_repos_own_file() {
        let dir = tempfile::tempdir().expect("tempdir");
        let cache = dir.path();
        let repo = Path::new("/repos/alpha");
        store(Some(cache), repo, &pulls());

        store(Some(cache), repo, &pulls()[..1]);

        assert_eq!(lookup(Some(cache), repo), Some(pulls()[..1].to_vec()));
        assert_eq!(index_at(cache).repos.len(), 1, "one standing list per repo");
    }

    #[test]
    fn the_cap_drops_the_oldest_repos() {
        let dir = tempfile::tempdir().expect("tempdir");
        let cache = dir.path();
        for index in 0..=MAX_CACHED_REPOS {
            store(Some(cache), Path::new(&format!("/repos/{index}")), &pulls());
        }

        assert_eq!(
            index_at(cache).repos.len(),
            MAX_CACHED_REPOS,
            "the cap holds"
        );
        assert!(
            !repo_file(cache, Path::new("/repos/0")).exists(),
            "the oldest fell off"
        );
        assert!(
            repo_file(cache, Path::new(&format!("/repos/{MAX_CACHED_REPOS}"))).exists(),
            "the newest stands"
        );
    }

    #[test]
    fn a_missing_or_corrupt_file_is_an_empty_cache() {
        let dir = tempfile::tempdir().expect("tempdir");
        let cache = dir.path();
        let repo = Path::new("/repos/alpha");
        assert!(lookup(Some(cache), repo).is_none());

        store(Some(cache), repo, &pulls());
        fs::write(repo_file(cache, repo), "not json at all").expect("writes");
        assert!(
            lookup(Some(cache), repo).is_none(),
            "a corrupt file is simply empty"
        );
        // And a store over the corrupt file stands again.
        store(Some(cache), repo, &pulls());
        assert!(lookup(Some(cache), repo).is_some());
    }

    #[test]
    fn a_corrupt_index_reads_empty_and_the_sweep_takes_what_it_no_longer_names() {
        let dir = tempfile::tempdir().expect("tempdir");
        let cache = dir.path();
        let alpha = Path::new("/repos/alpha");
        let beta = Path::new("/repos/beta");

        store(Some(cache), alpha, &pulls());
        store(Some(cache), beta, &pulls());
        fs::write(index_path(cache), "{ not json").expect("writes");

        // The index reads empty; the next store stands a fresh one and
        // the sweep takes every file the fresh index does not name.
        store(Some(cache), alpha, &pulls());

        assert!(lookup(Some(cache), alpha).is_some());
        assert!(!repo_file(cache, beta).exists(), "the unnamed repo fell");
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
