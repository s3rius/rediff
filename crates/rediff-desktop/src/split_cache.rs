//! The split cache: finished splits stored under the hash of the diff
//! they were split from. A review whose content has not moved — the
//! same branch at the same tip, the same staged state — is served the
//! stored chunks whole: the worktree moves to the reviewed tip, the
//! language servers the diff needs start, and the review stands up
//! without the split running. Content that moved hashes differently,
//! its entry no longer matches: the split runs again and the fresh
//! result replaces it.
//!
//! One file under the store directory — the recents' own — holds every
//! project's entries, oldest stored first, capped at
//! [`MAX_CACHED_SPLITS`]: past the cap the oldest fall off. Every read
//! and write is best-effort: a missing, unreadable, or corrupt file is
//! an empty cache, and a failed write is a logged miss of an
//! optimization — neither ever fails the review itself.

use std::{
    fs,
    io::Write as _,
    path::{Path, PathBuf},
};

use rediff_core::SplitChunk;
use serde::{Deserialize, Serialize};

use crate::worker::ReviewTarget;

/// How many splits the cache holds across all projects. The oldest
/// stored entry falls off when the cap is passed — a cache, never a
/// history.
const MAX_CACHED_SPLITS: usize = 32;

/// The on-disk shape: every entry, oldest stored first.
#[derive(Debug, Default, Serialize, Deserialize)]
pub struct SplitCacheFile {
    pub entries: Vec<CachedSplit>,
}

/// One target's finished split: what was reviewed — the repo root and
/// the target — the hash of the diff it stands on, and the chunks the
/// split produced.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CachedSplit {
    pub repo: PathBuf,
    pub target: ReviewTarget,
    pub diff_hash: String,
    pub chunks: Vec<SplitChunk>,
}

/// The cache file: `splits.json` under the store directory, `None`
/// where the platform offers no cache directory — caching off, every
/// review splits.
#[must_use]
pub fn default_path() -> Option<PathBuf> {
    crate::recent::store_dir().map(|dir| dir.join("splits.json"))
}

/// The cache key over a raw diff: a sha256 in hex — the spelling the
/// git digests carry. The diff's own bytes are the key's substance:
/// content that moved cannot hash to the stored entry.
#[must_use]
pub fn diff_hash(diff: &str) -> String {
    use sha2::{Digest as _, Sha256};
    let mut hasher = Sha256::new();
    hasher.update(diff.as_bytes());
    hasher
        .finalize()
        .iter()
        .fold(String::new(), |mut hex, byte| {
            use std::fmt::Write as _;
            let _ = write!(hex, "{byte:02x}");
            hex
        })
}

/// The chunks stored for `repo`'s `target` under `diff_hash`, `None`
/// when the cache holds nothing matching: no file, no entry, or an
/// entry whose diff hash moved with the content.
#[must_use]
pub fn lookup(
    path: Option<&Path>,
    repo: &Path,
    target: &ReviewTarget,
    diff_hash: &str,
) -> Option<Vec<SplitChunk>> {
    let entries = load(path)?;
    entries
        .into_iter()
        .find(|entry| entry.repo == repo && entry.target == *target && entry.diff_hash == diff_hash)
        .map(|entry| entry.chunks)
}

/// Store `chunks` as the split of `repo`'s `target` under `diff_hash`,
/// replacing any entry the target already held. The file keeps at most
/// [`MAX_CACHED_SPLITS`] entries: the oldest stored fall off. Best
/// effort — a failure is logged, never raised.
pub fn store(
    path: Option<&Path>,
    repo: &Path,
    target: &ReviewTarget,
    diff_hash: &str,
    chunks: &[SplitChunk],
) {
    let Some(path) = path else {
        // No cache directory on this platform: caching is off.
        return;
    };
    let mut entries = load(Some(path)).unwrap_or_default();
    // The target's own entry is replaced, not appended beside it: one
    // standing split per target.
    entries.retain(|entry| !(entry.repo == repo && entry.target == *target));
    entries.push(CachedSplit {
        repo: repo.to_path_buf(),
        target: target.clone(),
        diff_hash: diff_hash.to_owned(),
        chunks: chunks.to_vec(),
    });
    // The cap: the front of the list is the oldest stored.
    if entries.len() > MAX_CACHED_SPLITS {
        entries.drain(..entries.len() - MAX_CACHED_SPLITS);
    }
    write_file(path, &SplitCacheFile { entries });
}

/// Drop every entry `repo` holds: the config changed, and the groupings
/// were computed under the old one. Best effort — a missing file is
/// nothing to drop.
pub fn drop_for(path: Option<&Path>, repo: &Path) {
    let Some(path) = path else {
        return;
    };
    let Some(entries) = load(Some(path)) else {
        // No file (or none readable): nothing stands to drop.
        return;
    };
    if !entries.iter().any(|entry| entry.repo == repo) {
        // The repo holds nothing: no write, nothing touched.
        return;
    }
    let entries = entries
        .into_iter()
        .filter(|entry| entry.repo != repo)
        .collect();
    write_file(path, &SplitCacheFile { entries });
}

/// The stored entries, `None` when no file stands or none reads: a
/// missing, unreadable, or corrupt file is simply an empty cache.
fn load(path: Option<&Path>) -> Option<Vec<CachedSplit>> {
    let raw = fs::read_to_string(path?).ok()?;
    serde_json::from_str::<SplitCacheFile>(&raw)
        .map(|file| file.entries)
        .ok()
}

/// The atomic write: a temp file in the cache's directory renamed over
/// the target, so an interrupted write never leaves a half cache. Every
/// failure is logged — the cache is an optimization, never a
/// requirement.
fn write_file(path: &Path, file: &SplitCacheFile) {
    let raw = match serde_json::to_string(file) {
        Ok(raw) => raw,
        Err(err) => {
            tracing::warn!("the split cache could not be serialized: {err}");
            return;
        }
    };
    let Some(dir) = path.parent() else {
        tracing::warn!("cannot determine the directory of {}", path.display());
        return;
    };
    if let Err(err) = fs::create_dir_all(dir) {
        tracing::warn!("the split cache directory could not be created: {err}",);
        return;
    }
    let mut tmp = match tempfile::NamedTempFile::new_in(dir) {
        Ok(tmp) => tmp,
        Err(err) => {
            tracing::warn!(
                "the split cache temp file could not be created in {}: {err}",
                dir.display()
            );
            return;
        }
    };
    if let Err(err) = tmp.write_all(raw.as_bytes()) {
        tracing::warn!("the split cache temp file could not be written: {err}");
        return;
    }
    if let Err(err) = fs::rename(tmp.path(), path) {
        tracing::warn!("the split cache file could not be replaced: {err}");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The staged target — the simplest one to store.
    fn staged() -> ReviewTarget {
        ReviewTarget::WorkingTree
    }

    fn branch(name: &str) -> ReviewTarget {
        ReviewTarget::Branch {
            branch: name.to_owned(),
        }
    }

    fn pull_request(number: u64) -> ReviewTarget {
        ReviewTarget::PullRequest {
            number,
            title: "Add a thing".to_owned(),
            base: "main".to_owned(),
        }
    }

    fn chunks(name: &str) -> Vec<SplitChunk> {
        vec![SplitChunk {
            title: name.to_owned(),
            diff: format!("diff --git a/{name}.txt b/{name}.txt\n+{name}\n"),
            hunk_ids: vec![0, 2],
            test_hunks: vec![2],
        }]
    }

    /// The entries as they stand in the file.
    fn entries_at(path: &Path) -> Vec<CachedSplit> {
        let raw = fs::read_to_string(path).expect("the file reads");
        serde_json::from_str::<SplitCacheFile>(&raw)
            .expect("the file parses")
            .entries
    }

    #[test]
    fn a_stored_split_comes_back_under_its_diff_hash() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("splits.json");
        let repo = Path::new("/repos/alpha");
        let target = branch("feature");

        assert!(
            lookup(Some(&path), repo, &target, "hash-a").is_none(),
            "nothing stands yet"
        );
        store(Some(&path), repo, &target, "hash-a", &chunks("one"));

        assert_eq!(
            lookup(Some(&path), repo, &target, "hash-a"),
            Some(chunks("one"))
        );
        // A different diff hash — content moved — matches nothing.
        assert!(lookup(Some(&path), repo, &target, "hash-b").is_none());
        // Another target of the same repo: not the standing entry.
        assert!(lookup(Some(&path), repo, &branch("other"), "hash-a").is_none());
        // Another repo: the same hash means nothing across projects.
        assert!(lookup(Some(&path), Path::new("/repos/beta"), &target, "hash-a").is_none());
    }

    #[test]
    fn changed_content_replaces_the_standing_entry() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("splits.json");
        let repo = Path::new("/repos/alpha");
        let target = branch("feature");

        store(Some(&path), repo, &target, "hash-a", &chunks("one"));
        store(Some(&path), repo, &target, "hash-b", &chunks("two"));

        // The old hash no longer stands: content moved, the entry is
        // gone — replaced, not piled beside.
        assert!(lookup(Some(&path), repo, &target, "hash-a").is_none());
        assert_eq!(
            lookup(Some(&path), repo, &target, "hash-b"),
            Some(chunks("two"))
        );
        assert_eq!(entries_at(&path).len(), 1);
    }

    #[test]
    fn the_cache_keeps_only_the_newest_entries() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("splits.json");
        let repo = Path::new("/repos/alpha");

        for index in 0..MAX_CACHED_SPLITS + 2 {
            store(
                Some(&path),
                repo,
                &branch(&format!("b{index}")),
                "hash",
                &chunks(&format!("b{index}")),
            );
        }
        assert_eq!(entries_at(&path).len(), MAX_CACHED_SPLITS);
        // The two oldest fell off; the newest stand.
        assert!(lookup(Some(&path), repo, &branch("b0"), "hash").is_none());
        assert!(lookup(Some(&path), repo, &branch("b1"), "hash").is_none());
        assert!(lookup(Some(&path), repo, &branch("b2"), "hash").is_some());
        assert!(
            lookup(
                Some(&path),
                repo,
                &branch(&format!("b{}", MAX_CACHED_SPLITS + 1)),
                "hash"
            )
            .is_some()
        );
    }

    #[test]
    fn a_missing_or_corrupt_file_reads_as_an_empty_cache() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("splits.json");
        let repo = Path::new("/repos/alpha");

        assert!(lookup(Some(&path), repo, &staged(), "hash").is_none());
        fs::write(&path, "not json at all").expect("writes");
        assert!(lookup(Some(&path), repo, &staged(), "hash").is_none());
        // The cache still stands over a corrupt file: a store replaces it.
        store(Some(&path), repo, &staged(), "hash", &chunks("one"));
        assert_eq!(
            lookup(Some(&path), repo, &staged(), "hash"),
            Some(chunks("one"))
        );
    }

    #[test]
    fn drop_for_removes_every_entry_of_the_repo() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("splits.json");
        let alpha = Path::new("/repos/alpha");
        let beta = Path::new("/repos/beta");

        store(Some(&path), alpha, &staged(), "hash-a", &chunks("one"));
        store(
            Some(&path),
            alpha,
            &branch("feature"),
            "hash-b",
            &chunks("two"),
        );
        store(Some(&path), beta, &staged(), "hash-c", &chunks("three"));

        drop_for(Some(&path), alpha);

        assert!(lookup(Some(&path), alpha, &staged(), "hash-a").is_none());
        assert!(lookup(Some(&path), alpha, &branch("feature"), "hash-b").is_none());
        assert_eq!(
            lookup(Some(&path), beta, &staged(), "hash-c"),
            Some(chunks("three"))
        );

        // A repo holding nothing: no write, no failure — the file stands.
        drop_for(Some(&path), Path::new("/repos/gamma"));
        assert_eq!(
            lookup(Some(&path), beta, &staged(), "hash-c"),
            Some(chunks("three"))
        );
        // No file at all: nothing to drop, nothing created.
        drop_for(Some(&dir.path().join("gone").join("splits.json")), alpha);
        assert!(!dir.path().join("gone").exists());
    }

    #[test]
    fn the_round_trip_keeps_the_chunks_whole() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("splits.json");
        let repo = Path::new("/repos/alpha");
        let tricky = vec![SplitChunk {
            title: "тесты — «tests»".to_owned(),
            diff: "diff --git a/f.txt b/f.txt\n@@ -1 +1 @@\n-один\n+два\n\"quoted \\ line\"\n"
                .to_owned(),
            hunk_ids: vec![],
            test_hunks: vec![],
        }];
        store(Some(&path), repo, &staged(), "hash", &tricky);
        assert_eq!(lookup(Some(&path), repo, &staged(), "hash"), Some(tricky));
    }

    #[test]
    fn a_pull_request_split_round_trips_through_the_cache() {
        // The PR target rides the cache's serde: the stored entry
        // names the request it was split for, and the lookup finds
        // it again under the same diff hash.
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("splits.json");
        let repo = Path::new("/repos/alpha");
        let target = pull_request(42);

        store(Some(&path), repo, &target, "hash-pr", &chunks("pr-change"));
        assert_eq!(
            lookup(Some(&path), repo, &target, "hash-pr"),
            Some(chunks("pr-change"))
        );
        // Another request of the same repository: not the entry.
        assert!(lookup(Some(&path), repo, &pull_request(43), "hash-pr").is_none());
    }

    #[test]
    fn no_cache_directory_turns_the_cache_off() {
        let dir = tempfile::tempdir().expect("tempdir");
        let repo = Path::new("/repos/alpha");
        // None — the platform without a cache directory: nothing stored,
        // nothing found, nothing dropped, no failure anywhere.
        store(None, repo, &staged(), "hash", &chunks("one"));
        assert!(lookup(None, repo, &staged(), "hash").is_none());
        drop_for(None, repo);
        assert!(!dir.path().join("splits.json").exists());
    }
}
