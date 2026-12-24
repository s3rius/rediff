//! The split cache: finished splits stored per repository and per
//! target — one file under the cache directory for each reviewed
//! target, inside the repository's own directory, each named by the
//! hash of its path or name. A review whose content has not moved — the
//! same branch at the same tip, the same staged state — is served the
//! stored chunks whole: the worktree moves to the reviewed tip, the
//! language servers the diff needs start, and the review stands up
//! without the split running. Content that moved hashes differently, its
//! entry no longer matches: the split runs again and the fresh result
//! replaces it.
//!
//! Reading one review loads one file — a single monolith holding every
//! project's splits would be big to parse and grow with every branch
//! anyone ever reviews. The index (`index.json`) holds every standing
//! split, oldest stored first, capped at [`MAX_CACHED_SPLITS`]: past the
//! cap the oldest fall off, and the sweep takes their files with them.
//! Every read and write is best-effort, the cache module's rule —
//! neither ever fails the review itself.

use std::{
    collections::{HashMap, HashSet},
    path::{Path, PathBuf},
};

use rediff_core::SplitChunk;
use serde::{Deserialize, Serialize};
use sha2::{Digest as _, Sha256};

use crate::{cache, worker::ReviewTarget};

/// How many splits the cache holds across all projects — standing refs
/// in the index, one file apiece. The oldest stored entry falls off when
/// the cap is passed — a cache, never a history.
const MAX_CACHED_SPLITS: usize = 32;

/// The index's on-disk shape: every standing split, oldest stored first
/// — the order the cap falls from.
#[derive(Debug, Default, Serialize, Deserialize)]
pub struct SplitIndex {
    pub splits: Vec<SplitRef>,
}

/// One standing split's identity: the repo and the target it was split
/// for. The chunks themselves stand in the target's own file under the
/// repo's directory.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SplitRef {
    pub repo: PathBuf,
    pub target: ReviewTarget,
}

/// The stored shape's version, written with every entry. A read stands
/// at a version it does not know simply nothing: the split runs again
/// and the fresh shape replaces it. Version 1 added the Tests filter's
/// rendered variants to [`SplitChunk`] — chunks stored before them
/// carry none, and serving those would show the test hunks the filter
/// must hide.
const CACHE_VERSION: u32 = 1;

/// One target's finished split — the file under the repo's directory:
/// what was reviewed, the hash of the diff it stands on, and the chunks
/// the split produced.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CachedSplit {
    pub repo: PathBuf,
    pub target: ReviewTarget,
    pub diff_hash: String,
    /// The stored shape's version; entries written before it stood read
    /// back at 0 — simply nothing standing.
    #[serde(default)]
    version: u32,
    pub chunks: Vec<SplitChunk>,
}

/// The cache directory: `splits` under the store directory, `None` where
/// the platform offers no cache directory — caching off, every review
/// splits.
#[must_use]
pub fn default_dir() -> Option<PathBuf> {
    cache::default_dir("splits")
}

/// Remove the old layout's single cache file — `splits.json` under the
/// store directory, the monolith this cache replaced. It would stand
/// beside the per-repository caches forever, holding every project's
/// splits it used to.
pub fn remove_legacy() {
    if let Some(dir) = crate::recent::store_dir() {
        cache::remove_legacy_at(&dir.join("splits.json"), "split cache");
    }
}

/// The cache key over a raw diff: a sha256 in hex — the spelling the git
/// digests carry. The diff's own bytes are the key's substance: content
/// that moved cannot hash to the stored entry.
#[must_use]
pub fn diff_hash(diff: &str) -> String {
    cache::digest_hex(diff.as_bytes())
}

/// The chunks stored for `repo`'s `target` under `diff_hash`, `None`
/// when the cache holds nothing matching: no file, no entry, an entry
/// whose diff hash moved with the content, or one written at a shape
/// this build does not read. One review's read touches its own file —
/// never another project's, never another target's.
#[must_use]
pub fn lookup(
    dir: Option<&Path>,
    repo: &Path,
    target: &ReviewTarget,
    diff_hash: &str,
) -> Option<Vec<SplitChunk>> {
    let dir = dir?;
    let split: CachedSplit = cache::read_json(&split_file(dir, repo, target))?;
    // The file stands under the repo's and the target's keys; its content
    // still names them, carries the matching hash, and was written at the
    // shape this build reads — a mismatch is simply nothing standing, and
    // the split runs again over it.
    if split.version != CACHE_VERSION
        || split.repo != cache::identity(repo)
        || split.target != *target
        || split.diff_hash != diff_hash
    {
        return None;
    }
    Some(split.chunks)
}

/// Store `chunks` as the split of `repo`'s `target` under `diff_hash`,
/// replacing whatever stood in the target's file — one standing split
/// per target. The index keeps at most [`MAX_CACHED_SPLITS`] refs: the
/// oldest stored fall off, and the sweep takes their files with them.
/// Best effort — a failure is logged, never raised.
pub fn store(
    dir: Option<&Path>,
    repo: &Path,
    target: &ReviewTarget,
    diff_hash: &str,
    chunks: &[SplitChunk],
) {
    let Some(dir) = dir else {
        // No cache directory on this platform: caching is off.
        return;
    };
    let repo = cache::identity(repo);
    let key = target_key(target);
    cache::write_json(
        &split_file(dir, &repo, target),
        &CachedSplit {
            repo: repo.clone(),
            target: target.clone(),
            diff_hash: diff_hash.to_owned(),
            version: CACHE_VERSION,
            chunks: chunks.to_vec(),
        },
        "split cache",
    );
    // The index: this split's ref moves to the newest end — the front of
    // the list is the oldest stored. The ref replaces whatever stands
    // under the repo and the target's key — a retitled request keeps its
    // file standing, so the title alone must not multiply the ref.
    let mut index: SplitIndex = cache::load_index(dir).unwrap_or_default();
    cache::touch(
        &mut index.splits,
        SplitRef {
            repo: repo.clone(),
            target: target.clone(),
        },
        MAX_CACHED_SPLITS,
        |r| r.repo == repo && target_key(&r.target) == key,
    );
    cache::write_index(dir, &index, "split cache");
    // The sweep: every file the index no longer stands behind falls —
    // the cap's evictees and orphans alike.
    let mut known: HashMap<String, HashSet<String>> = HashMap::new();
    for r in &index.splits {
        known
            .entry(cache::repo_key(&r.repo))
            .or_default()
            .insert(target_key(&r.target));
    }
    cache::sweep_grouped(dir, &known, "split cache");
}

/// Drop every split `repo` holds — its whole directory, and its refs in
/// the index: the config changed, and the groupings were computed under
/// the old one. Best effort — nothing standing is nothing to drop, and a
/// missing directory is nothing created.
pub fn drop_for(dir: Option<&Path>, repo: &Path) {
    let Some(dir) = dir else {
        return;
    };
    let repo = cache::identity(repo);
    let repo_dir = repo_dir(dir, &repo);
    if repo_dir.exists()
        && let Err(err) = std::fs::remove_dir_all(&repo_dir)
    {
        tracing::warn!(
            "the split cache directory {} could not be dropped: {err}",
            repo_dir.display()
        );
    }
    let Some(mut index) = cache::load_index::<SplitIndex>(dir) else {
        // No index stands: the directory was all the repo held.
        return;
    };
    let before = index.splits.len();
    index.splits.retain(|r| r.repo != repo);
    if index.splits.len() != before {
        cache::write_index(dir, &index, "split cache");
    }
}

/// The repo's directory under the cache directory: the repo's hashed key
/// — two projects never share a cache directory.
fn repo_dir(dir: &Path, repo: &Path) -> PathBuf {
    dir.join(cache::repo_key(repo))
}

/// The target's file name under the repo's directory: a sha256 in hex
/// over the target spelled out — the same discriminators the comments'
/// filenames carry. A pull request's number alone names its file: a
/// retitled request keeps the split standing for it.
fn target_key(target: &ReviewTarget) -> String {
    let mut hasher = Sha256::new();
    match target {
        ReviewTarget::WorkingTree => hasher.update(b"working-tree"),
        ReviewTarget::Branch { branch } => {
            hasher.update(b"branch:");
            hasher.update(branch.as_bytes());
        }
        ReviewTarget::PullRequest { number, .. } => {
            hasher.update(b"pull-request:");
            hasher.update(number.to_string().as_bytes());
        }
    }
    cache::hex(&hasher.finalize())
}

/// The target's split file: the repo's directory, the target's name.
fn split_file(dir: &Path, repo: &Path, target: &ReviewTarget) -> PathBuf {
    repo_dir(dir, repo).join(format!("{}.json", target_key(target)))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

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
            diff_without_tests: String::new(),
            diff_only_tests: String::new(),
            hunk_ids: vec![0, 2],
            test_hunks: vec![2],
        }]
    }

    /// The index as it stands in the file.
    fn index_at(dir: &Path) -> SplitIndex {
        cache::read_json(&cache::index_path(dir)).expect("the index reads")
    }

    /// The names standing directly under the cache directory, sorted.
    fn names_at(dir: &Path) -> Vec<String> {
        let mut names: Vec<String> = fs::read_dir(dir)
            .expect("the cache directory reads")
            .filter_map(Result::ok)
            .map(|entry| entry.file_name().to_string_lossy().into_owned())
            .collect();
        names.sort();
        names
    }

    #[test]
    fn a_stored_split_comes_back_under_its_diff_hash() {
        let dir = tempfile::tempdir().expect("tempdir");
        let cache_dir = dir.path();
        let repo = Path::new("/repos/alpha");
        let target = branch("feature");

        assert!(
            lookup(Some(cache_dir), repo, &target, "hash-a").is_none(),
            "nothing stands yet"
        );
        store(Some(cache_dir), repo, &target, "hash-a", &chunks("one"));

        assert_eq!(
            lookup(Some(cache_dir), repo, &target, "hash-a"),
            Some(chunks("one"))
        );
        // A different diff hash — content moved — matches nothing.
        assert!(lookup(Some(cache_dir), repo, &target, "hash-b").is_none());
        // Another target of the same repo: not the standing split.
        assert!(lookup(Some(cache_dir), repo, &branch("other"), "hash-a").is_none());
        // Another repo: the same hash means nothing across projects.
        assert!(lookup(Some(cache_dir), Path::new("/repos/beta"), &target, "hash-a").is_none());
    }

    /// An entry written at a shape this build does not read stands for
    /// nothing: the split runs again over it. The version field is how
    /// a pre-variants entry — one whose chunks carry no Tests-filter
    /// views — fails to stand, rather than serving test hunks the filter
    /// must hide.
    #[test]
    fn an_entry_from_an_older_shape_stands_for_nothing() {
        let dir = tempfile::tempdir().expect("tempdir");
        let cache_dir = dir.path();
        let repo = Path::new("/repos/alpha");
        let target = branch("feature");
        store(Some(cache_dir), repo, &target, "hash-a", &chunks("one"));

        // The entry stands as this build wrote it.
        assert_eq!(
            lookup(Some(cache_dir), repo, &target, "hash-a"),
            Some(chunks("one"))
        );

        // An entry written before the version field stood — the shape an
        // older build left behind — reads back at version 0.
        let path = split_file(cache_dir, repo, &target);
        let mut value: serde_json::Value =
            serde_json::from_str(&fs::read_to_string(&path).expect("reads")).expect("parses");
        value.as_object_mut().expect("object").remove("version");
        fs::write(&path, serde_json::to_string(&value).expect("serializes")).expect("writes");
        assert!(
            lookup(Some(cache_dir), repo, &target, "hash-a").is_none(),
            "a pre-version entry must not stand"
        );

        // An entry at a version this build does not know stands for
        // nothing either.
        store(Some(cache_dir), repo, &target, "hash-b", &chunks("two"));
        let mut value: serde_json::Value = serde_json::from_str(
            &fs::read_to_string(split_file(cache_dir, repo, &target)).expect("reads"),
        )
        .expect("parses");
        value["version"] = serde_json::json!(99);
        fs::write(
            split_file(cache_dir, repo, &target),
            serde_json::to_string(&value).expect("serializes"),
        )
        .expect("writes");
        assert!(lookup(Some(cache_dir), repo, &target, "hash-b").is_none());
    }

    #[test]
    fn every_target_of_a_repo_stands_in_its_own_file() {
        let dir = tempfile::tempdir().expect("tempdir");
        let cache_dir = dir.path();
        let repo = Path::new("/repos/alpha");

        store(
            Some(cache_dir),
            repo,
            &branch("feature"),
            "hash-a",
            &chunks("one"),
        );
        store(
            Some(cache_dir),
            repo,
            &branch("bugfix"),
            "hash-b",
            &chunks("two"),
        );
        store(Some(cache_dir), repo, &staged(), "hash-c", &chunks("three"));

        // Every target stands on its own: storing one never disturbs
        // another — branches are cached separately.
        assert_eq!(
            lookup(Some(cache_dir), repo, &branch("feature"), "hash-a"),
            Some(chunks("one"))
        );
        assert_eq!(
            lookup(Some(cache_dir), repo, &branch("bugfix"), "hash-b"),
            Some(chunks("two"))
        );
        assert_eq!(
            lookup(Some(cache_dir), repo, &staged(), "hash-c"),
            Some(chunks("three"))
        );
        // Three targets, three files under the repo's directory.
        assert_eq!(
            fs::read_dir(repo_dir(cache_dir, repo))
                .expect("reads")
                .count(),
            3
        );
        // And the index carries every one of them.
        assert_eq!(index_at(cache_dir).splits.len(), 3);
    }

    #[test]
    fn changed_content_replaces_the_standing_split() {
        let dir = tempfile::tempdir().expect("tempdir");
        let cache_dir = dir.path();
        let repo = Path::new("/repos/alpha");
        let target = branch("feature");

        store(Some(cache_dir), repo, &target, "hash-a", &chunks("one"));
        store(Some(cache_dir), repo, &target, "hash-b", &chunks("two"));

        // The old hash no longer stands: content moved, the entry is
        // gone — replaced, not piled beside.
        assert!(lookup(Some(cache_dir), repo, &target, "hash-a").is_none());
        assert_eq!(
            lookup(Some(cache_dir), repo, &target, "hash-b"),
            Some(chunks("two"))
        );
        // One file stands under the target: replaced, not piled beside.
        assert_eq!(
            fs::read_dir(repo_dir(cache_dir, repo))
                .expect("reads")
                .count(),
            1
        );
        assert_eq!(index_at(cache_dir).splits.len(), 1);
    }

    #[test]
    fn the_cache_keeps_only_the_newest_splits() {
        let dir = tempfile::tempdir().expect("tempdir");
        let cache_dir = dir.path();
        let repo = Path::new("/repos/alpha");

        for index in 0..MAX_CACHED_SPLITS + 2 {
            store(
                Some(cache_dir),
                repo,
                &branch(&format!("b{index}")),
                "hash",
                &chunks(&format!("b{index}")),
            );
        }
        assert_eq!(index_at(cache_dir).splits.len(), MAX_CACHED_SPLITS);
        // The two oldest fell off; the newest stand.
        assert!(lookup(Some(cache_dir), repo, &branch("b0"), "hash").is_none());
        assert!(lookup(Some(cache_dir), repo, &branch("b1"), "hash").is_none());
        assert!(lookup(Some(cache_dir), repo, &branch("b2"), "hash").is_some());
        assert!(
            lookup(
                Some(cache_dir),
                repo,
                &branch(&format!("b{}", MAX_CACHED_SPLITS + 1)),
                "hash"
            )
            .is_some()
        );
        // The evictees' files fell with them.
        assert_eq!(
            fs::read_dir(repo_dir(cache_dir, repo))
                .expect("reads")
                .count(),
            MAX_CACHED_SPLITS
        );
    }

    #[test]
    fn a_missing_or_corrupt_file_reads_as_an_empty_cache() {
        let dir = tempfile::tempdir().expect("tempdir");
        let cache_dir = dir.path();
        let repo = Path::new("/repos/alpha");

        assert!(lookup(Some(cache_dir), repo, &staged(), "hash").is_none());
        store(Some(cache_dir), repo, &staged(), "hash", &chunks("one"));
        fs::write(split_file(cache_dir, repo, &staged()), "not json at all").expect("writes");
        assert!(lookup(Some(cache_dir), repo, &staged(), "hash").is_none());
        // The cache still stands over a corrupt file: a store replaces it.
        store(Some(cache_dir), repo, &staged(), "hash", &chunks("two"));
        assert_eq!(
            lookup(Some(cache_dir), repo, &staged(), "hash"),
            Some(chunks("two"))
        );
    }

    #[test]
    fn a_corrupt_index_reads_empty_and_the_sweep_takes_what_it_no_longer_names() {
        let dir = tempfile::tempdir().expect("tempdir");
        let cache_dir = dir.path();
        let alpha = Path::new("/repos/alpha");
        let beta = Path::new("/repos/beta");

        store(Some(cache_dir), alpha, &staged(), "hash-a", &chunks("one"));
        store(Some(cache_dir), beta, &staged(), "hash-b", &chunks("two"));
        fs::write(cache::index_path(cache_dir), "{ not json").expect("writes");

        // The index reads empty; the next store stands a fresh one and
        // the sweep takes every file the fresh index does not name.
        store(
            Some(cache_dir),
            alpha,
            &staged(),
            "hash-c",
            &chunks("three"),
        );

        assert_eq!(
            lookup(Some(cache_dir), alpha, &staged(), "hash-c"),
            Some(chunks("three"))
        );
        assert!(lookup(Some(cache_dir), beta, &staged(), "hash-b").is_none());
        assert!(!repo_dir(cache_dir, beta).exists(), "the unnamed repo fell");
    }

    #[test]
    fn drop_for_removes_every_split_of_the_repo() {
        let dir = tempfile::tempdir().expect("tempdir");
        let cache_dir = dir.path();
        let alpha = Path::new("/repos/alpha");
        let beta = Path::new("/repos/beta");

        store(Some(cache_dir), alpha, &staged(), "hash-a", &chunks("one"));
        store(
            Some(cache_dir),
            alpha,
            &branch("feature"),
            "hash-b",
            &chunks("two"),
        );
        store(Some(cache_dir), beta, &staged(), "hash-c", &chunks("three"));

        drop_for(Some(cache_dir), alpha);

        assert!(lookup(Some(cache_dir), alpha, &staged(), "hash-a").is_none());
        assert!(lookup(Some(cache_dir), alpha, &branch("feature"), "hash-b").is_none());
        assert!(
            !repo_dir(cache_dir, alpha).exists(),
            "the repo's directory falls whole"
        );
        assert_eq!(
            lookup(Some(cache_dir), beta, &staged(), "hash-c"),
            Some(chunks("three"))
        );

        // A repo holding nothing: no write, nothing touched.
        let before = names_at(cache_dir);
        drop_for(Some(cache_dir), Path::new("/repos/gamma"));
        assert_eq!(names_at(cache_dir), before);
        // No directory at all: nothing to drop, nothing created.
        drop_for(Some(&dir.path().join("gone")), alpha);
        assert!(!dir.path().join("gone").exists());
    }

    #[test]
    fn the_round_trip_keeps_the_chunks_whole() {
        let dir = tempfile::tempdir().expect("tempdir");
        let cache_dir = dir.path();
        let repo = Path::new("/repos/alpha");
        let tricky = vec![SplitChunk {
            title: "тесты — «tests»".to_owned(),
            diff: "diff --git a/f.txt b/f.txt\n@@ -1 +1 @@\n-один\n+два\n\"quoted \\ line\"\n"
                .to_owned(),
            diff_without_tests: String::new(),
            diff_only_tests: String::new(),
            hunk_ids: vec![],
            test_hunks: vec![],
        }];
        store(Some(cache_dir), repo, &staged(), "hash", &tricky);
        assert_eq!(
            lookup(Some(cache_dir), repo, &staged(), "hash"),
            Some(tricky)
        );
    }

    #[test]
    fn a_pull_request_split_round_trips_through_the_cache() {
        // The PR target rides the cache's serde: the stored entry names
        // the request it was split for, and the lookup finds it again
        // under the same diff hash. The file stands under the request's
        // number alone.
        let dir = tempfile::tempdir().expect("tempdir");
        let cache_dir = dir.path();
        let repo = Path::new("/repos/alpha");
        let target = pull_request(42);

        store(
            Some(cache_dir),
            repo,
            &target,
            "hash-pr",
            &chunks("pr-change"),
        );
        assert_eq!(
            lookup(Some(cache_dir), repo, &target, "hash-pr"),
            Some(chunks("pr-change"))
        );
        // Another request of the same repository: not the entry.
        assert!(lookup(Some(cache_dir), repo, &pull_request(43), "hash-pr").is_none());

        // A retitled request misses the standing entry — the split runs
        // again — but the file stands under the number: the fresh title
        // replaces it in place.
        let retitled = ReviewTarget::PullRequest {
            number: 42,
            title: "A new name".to_owned(),
            base: "main".to_owned(),
        };
        assert!(lookup(Some(cache_dir), repo, &retitled, "hash-pr").is_none());
        store(
            Some(cache_dir),
            repo,
            &retitled,
            "hash-pr",
            &chunks("pr-change"),
        );
        assert_eq!(
            fs::read_dir(repo_dir(cache_dir, repo))
                .expect("reads")
                .count(),
            1,
            "one file per request, however many titles"
        );
        assert_eq!(index_at(cache_dir).splits.len(), 1);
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
        assert_eq!(fs::read_dir(dir.path()).expect("reads").count(), 0);
    }
}
