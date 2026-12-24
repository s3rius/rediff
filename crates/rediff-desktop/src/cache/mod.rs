//! The cache module: the disk-cache machinery every per-domain cache
//! rides — one module owns the rules, the domains declare their shapes.
//!
//! A cache remembers, it does not police: a fetch that fails leaves the
//! stored answer standing. Every read and write is best-effort — a
//! missing, unreadable, or corrupt file is an empty cache, and a failed
//! write is a logged miss of an optimization; neither ever fails the
//! review, the open, or the sheet behind it. Where the platform offers
//! no cache directory, caching is off and every entry fetches.
//!
//! What the module owns: the repo's [`identity`] (canonicalized where it
//! can be read, as it stands where it cannot, so a symlinked repo never
//! stands under two keys), the digest spelling, the atomic write (a temp
//! file renamed over the target, so an interrupted write never leaves a
//! half cache), the best-effort read, the file naming, and — for the
//! caches that cap — the index bookkeeping ([`touch`]) and the sweeps
//! ([`sweep_flat`], [`sweep_grouped`]) that take what the index no longer
//! stands behind.
//!
//! The adapters ride beside it — [`pr`], [`checks`], [`threads`],
//! [`reviews`], [`logs`], [`splits`] — each declaring its directory name,
//! key shape, payload, and eviction policy, and keeping its own on-disk
//! envelope: the field names a stored answer carries are the domain's
//! contract with the disk. `crate::comments` is deliberately not one of
//! them: a store, not a cache — its own directory, versioned keys, and
//! a migration of its own.

use std::{
    collections::{HashMap, HashSet},
    fmt::{self, Write as _},
    fs,
    io::Write as _,
    path::{Path, PathBuf},
};

use serde::{Serialize, de::DeserializeOwned};
use sha2::{Digest as _, Sha256};

pub mod checks;
pub mod logs;
pub mod pr;
pub mod reviews;
pub mod splits;
pub mod threads;

/// The repo's identity: the canonicalized path where it can be read, the
/// path as it stands where it cannot — so a symlinked repo never stands
/// under two keys.
#[must_use]
pub fn identity(repo: &Path) -> PathBuf {
    repo.canonicalize().unwrap_or_else(|_| repo.to_path_buf())
}

/// A digest spelled in hex — the spelling the git digests carry.
#[must_use]
pub fn hex(bytes: &[u8]) -> String {
    bytes
        .iter()
        .fold(String::with_capacity(bytes.len() * 2), |mut hex, byte| {
            let _ = write!(hex, "{byte:02x}");
            hex
        })
}

/// A sha256 in hex — the spelling the git digests carry.
#[must_use]
pub fn digest_hex(bytes: &[u8]) -> String {
    hex(&Sha256::digest(bytes))
}

/// The cache directory for `name` under the store directory, `None`
/// where the platform offers no cache directory — caching off.
#[must_use]
pub fn default_dir(name: &str) -> Option<PathBuf> {
    crate::recent::store_dir().map(|dir| dir.join(name))
}

/// The repo's hashed key: a sha256 in hex over its identity's display —
/// two projects never share a cache file.
#[must_use]
pub fn repo_key(repo: &Path) -> String {
    digest_hex(identity(repo).display().to_string().as_bytes())
}

/// A repository's own file under the cache directory — the pull-request
/// cache's shape: the repo's hashed name and nothing else.
#[must_use]
pub fn flat_file(dir: &Path, repo: &Path) -> PathBuf {
    dir.join(format!("{}.json", repo_key(repo)))
}

/// A keyed file under the cache directory: the repo's hash followed by
/// the key's spelling — two keys never share a cache file.
#[must_use]
pub fn keyed_file(dir: &Path, repo: &Path, key: impl fmt::Display) -> PathBuf {
    dir.join(format!("{}-{key}.json", repo_key(repo)))
}

/// The index file under the cache directory.
#[must_use]
pub fn index_path(dir: &Path) -> PathBuf {
    dir.join("index.json")
}

/// The atomic write: a temp file in the target's directory renamed over
/// the target, so an interrupted write never leaves a half cache. Every
/// failure is logged — the cache is an optimization, never a requirement.
pub fn write_json(path: &Path, value: &impl Serialize, what: &str) {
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

/// The best-effort read: a missing, unreadable, or corrupt file is
/// simply `None` — an empty cache, never a failure.
#[must_use]
pub fn read_json<T: DeserializeOwned>(path: &Path) -> Option<T> {
    let raw = fs::read_to_string(path).ok()?;
    serde_json::from_str(&raw).ok()
}

/// Remove a legacy file at `path` — a missing file is the common case,
/// nothing to remove. Best effort: a failure is logged, never raised.
pub fn remove_legacy_at(path: &Path, what: &str) {
    match fs::remove_file(path) {
        Ok(()) => tracing::info!("the legacy {what} {} is gone", path.display()),
        // A missing file is the common case: nothing ever stood.
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
        Err(err) => {
            tracing::warn!(
                "the legacy {what} {} could not be removed: {err}",
                path.display()
            );
        }
    }
}

/// The index, `None` when no file stands or none reads: a missing,
/// unreadable, or corrupt file is simply an empty index — and the next
/// sweep takes every file the empty index no longer stands behind.
#[must_use]
pub fn load_index<T: DeserializeOwned>(dir: &Path) -> Option<T> {
    read_json(&index_path(dir))
}

/// Write the index under the cache directory, riding the atomic write.
pub fn write_index<T: Serialize>(dir: &Path, index: &T, what: &str) {
    write_json(&index_path(dir), index, what);
}

/// Stand `entry` up at the newest end of `entries` — the front of the
/// list is the oldest stored — and drain past the `cap`. `same` judges
/// which standing entry `entry` replaces: the adapter's own declaration
/// of what "the same answer" means (the pull-request cache weighs whole
/// paths; the split cache weighs a target by the discriminators its file
/// stands under, not by every field it carries).
pub fn touch<T, F>(entries: &mut Vec<T>, entry: T, cap: usize, same: F)
where
    F: Fn(&T) -> bool,
{
    entries.retain(|standing| !same(standing));
    entries.push(entry);
    if entries.len() > cap {
        entries.drain(..entries.len() - cap);
    }
}

/// Take every flat file the index no longer stands behind: the cap's
/// evictees and orphans alike, anything a corrupt index left
/// unaccounted for. The cache directory holds only what the index
/// names — the index itself and anything that is not a JSON file stay.
/// Best effort: a failure is logged, never raised.
pub fn sweep_flat(dir: &Path, known: &HashSet<String>, what: &str) {
    let standing_index = index_path(dir);
    let Ok(entries) = fs::read_dir(dir) else {
        // No directory to sweep.
        return;
    };
    for entry in entries.filter_map(Result::ok) {
        let path = entry.path();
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
            tracing::warn!("the {what} could not sweep {}: {err}", path.display());
        }
    }
}

/// Take every file the grouped index no longer stands behind: a whole
/// repo directory whose key the index does not name falls with its
/// files, and inside a named repo's directory only the keys the index
/// carries stand. The cache directory holds only what the index names.
/// Best effort: a failure is logged, never raised.
pub fn sweep_grouped(dir: &Path, known: &HashMap<String, HashSet<String>>, what: &str) {
    let Ok(repos) = fs::read_dir(dir) else {
        // No directory to sweep.
        return;
    };
    for repo_entry in repos.filter_map(Result::ok) {
        let repo_path = repo_entry.path();
        // Only a directory is a repo's: the index file and anything
        // else flat stands aside.
        if !repo_path.is_dir() {
            continue;
        }
        let Some(stem) = repo_path
            .file_name()
            .map(|name| name.to_string_lossy().into_owned())
        else {
            continue;
        };
        let Some(targets) = known.get(&stem) else {
            // The repo stands behind nothing the index names: the
            // whole directory falls.
            if let Err(err) = fs::remove_dir_all(&repo_path) {
                tracing::warn!("the {what} could not sweep {}: {err}", repo_path.display());
            }
            continue;
        };
        let Ok(files) = fs::read_dir(&repo_path) else {
            continue;
        };
        for file in files.filter_map(Result::ok) {
            let path = file.path();
            if path.extension().is_none_or(|ext| ext != "json") {
                continue;
            }
            let Some(stem) = path
                .file_stem()
                .map(|stem| stem.to_string_lossy().into_owned())
            else {
                continue;
            };
            if targets.contains(&stem) {
                continue;
            }
            if let Err(err) = fs::remove_file(&path) {
                tracing::warn!("the {what} could not sweep {}: {err}", path.display());
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The identity of a path that cannot be canonicalized stands as it
    /// stands — and a path that can be read takes its canonical shape.
    #[test]
    fn the_identity_canonicalizes_where_it_can_and_stands_as_is_where_it_cannot() {
        let dir = tempfile::tempdir().expect("tempdir");
        assert_eq!(
            identity(dir.path()),
            dir.path().canonicalize().expect("canonical")
        );
        let nowhere = Path::new("/repos/no-such-repo");
        assert_eq!(
            identity(nowhere),
            nowhere,
            "the unreadable stands as it stands"
        );
    }

    /// The hex spelling the git digests carry.
    #[test]
    fn the_hex_spelling_is_the_git_digests() {
        assert_eq!(hex(&[0x0a, 0xff, 0x00]), "0aff00");
        assert_eq!(hex(&[]), "");
    }

    /// The sha256 spelling — the known digest of the known bytes.
    #[test]
    fn the_digest_is_the_sha256_in_hex() {
        assert_eq!(
            digest_hex(b"abc"),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
    }

    /// The repo's key rides its identity: the same repo under the same
    /// path keys the same, two projects never share a key.
    #[test]
    fn the_repo_key_is_stable_per_project() {
        let alpha = Path::new("/repos/alpha");
        let beta = Path::new("/repos/beta");
        assert_eq!(repo_key(alpha), repo_key(alpha));
        assert_ne!(repo_key(alpha), repo_key(beta));
    }

    /// The file naming: a repository's own file, and a keyed file under
    /// the repo's hash.
    #[test]
    fn the_file_names_follow_the_repo_hash() {
        let dir = tempfile::tempdir().expect("tempdir");
        let repo = Path::new("/repos/alpha");
        let key = repo_key(repo);

        assert_eq!(
            flat_file(dir.path(), repo),
            dir.path().join(format!("{key}.json"))
        );
        assert_eq!(
            keyed_file(dir.path(), repo, 12),
            dir.path().join(format!("{key}-12.json"))
        );
        assert_eq!(index_path(dir.path()), dir.path().join("index.json"));
    }

    /// The round trip the caches ride on: a written answer reads back,
    /// and a store over a standing file replaces it whole.
    #[test]
    fn the_written_answer_reads_back_and_replaces_whole() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("nested").join("answer.json");

        write_json(&path, &vec![1u64, 2, 3], "the test cache");
        assert_eq!(read_json::<Vec<u64>>(&path), Some(vec![1, 2, 3]));

        write_json(&path, &vec![9u64], "the test cache");
        assert_eq!(read_json::<Vec<u64>>(&path), Some(vec![9]));
    }

    /// A missing, unreadable, or corrupt file is an empty cache — never
    /// a failure.
    #[test]
    fn a_missing_or_corrupt_file_is_an_empty_cache() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("answer.json");

        assert!(read_json::<Vec<u64>>(&path).is_none(), "no file stands");

        fs::write(&path, "not json at all").expect("writes");
        assert!(
            read_json::<Vec<u64>>(&path).is_none(),
            "a corrupt file is simply empty"
        );

        // And a write over the corrupt file stands again.
        write_json(&path, &vec![1u64], "the test cache");
        assert_eq!(read_json::<Vec<u64>>(&path), Some(vec![1]));
    }

    /// The index round trips, and a corrupt index reads empty.
    #[test]
    fn the_index_round_trips_and_a_corrupt_one_reads_empty() {
        let dir = tempfile::tempdir().expect("tempdir");
        assert!(load_index::<Vec<u64>>(dir.path()).is_none());

        write_index(dir.path(), &vec![1u64, 2], "the test cache");
        assert_eq!(load_index::<Vec<u64>>(dir.path()), Some(vec![1, 2]));

        fs::write(index_path(dir.path()), "{ not json").expect("writes");
        assert!(
            load_index::<Vec<u64>>(dir.path()).is_none(),
            "a corrupt index is simply empty"
        );
    }

    /// The touched entry moves to the newest end, the entries `same`
    /// judges it replaces fall, and past the cap the oldest drain.
    #[test]
    fn touch_moves_to_the_newest_end_and_drains_past_the_cap() {
        let mut entries = vec![1u64, 2, 3];
        touch(&mut entries, 2, 10, |e| *e == 2);
        assert_eq!(entries, vec![1, 3, 2], "the standing entry moved");

        touch(&mut entries, 4, 3, |e| *e == 4);
        assert_eq!(entries, vec![3, 2, 4], "the oldest drained past the cap");
    }

    /// The flat sweep takes every file the index no longer stands
    /// behind — the index itself and non-JSON files stay.
    #[test]
    fn the_flat_sweep_takes_what_the_index_no_longer_names() {
        let dir = tempfile::tempdir().expect("tempdir");
        let known: HashSet<String> = HashSet::from(["alpha".to_owned()]);
        fs::write(dir.path().join("alpha.json"), "{}").expect("writes");
        fs::write(dir.path().join("beta.json"), "{}").expect("writes");
        fs::write(index_path(dir.path()), "{}").expect("writes");
        fs::write(dir.path().join("notes.txt"), "stays").expect("writes");

        sweep_flat(dir.path(), &known, "the test cache");

        assert!(dir.path().join("alpha.json").exists(), "the known stands");
        assert!(!dir.path().join("beta.json").exists(), "the unnamed fell");
        assert!(index_path(dir.path()).exists(), "the index stays");
        assert!(dir.path().join("notes.txt").exists(), "non-JSON stays");
    }

    /// The grouped sweep takes a whole unnamed repo directory and, inside
    /// a named one, only the files the index does not carry.
    #[test]
    fn the_grouped_sweep_takes_whole_unnamed_repos_and_unnamed_keys() {
        let dir = tempfile::tempdir().expect("tempdir");
        let mut known: HashMap<String, HashSet<String>> = HashMap::new();
        known
            .entry("aaa".to_owned())
            .or_default()
            .insert("one".to_owned());

        fs::create_dir(dir.path().join("aaa")).expect("dirs");
        fs::write(dir.path().join("aaa").join("one.json"), "{}").expect("writes");
        fs::write(dir.path().join("aaa").join("two.json"), "{}").expect("writes");
        fs::create_dir(dir.path().join("bbb")).expect("dirs");
        fs::write(dir.path().join("bbb").join("three.json"), "{}").expect("writes");

        sweep_grouped(dir.path(), &known, "the test cache");

        assert!(dir.path().join("aaa").exists(), "the named repo stands");
        assert!(
            dir.path().join("aaa").join("one.json").exists(),
            "the carried key stands"
        );
        assert!(
            !dir.path().join("aaa").join("two.json").exists(),
            "the unnamed key fell"
        );
        assert!(
            !dir.path().join("bbb").exists(),
            "the unnamed repo fell whole"
        );
    }

    /// The legacy removal: a standing file goes, a missing one is the
    /// common case and stands silently.
    #[test]
    fn the_legacy_removal_takes_a_standing_file_and_silences_a_missing_one() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("legacy.json");

        remove_legacy_at(&path, "the test cache"); // missing: silence, no panic
        fs::write(&path, "{}").expect("writes");
        remove_legacy_at(&path, "the test cache");
        assert!(!path.exists(), "the standing legacy file is gone");
    }
}
