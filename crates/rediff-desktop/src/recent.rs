//! Recent project directories: `recent.json` under
//! `dirs::cache_dir()/rediff-desktop/`, most-recent-first, uncapped —
//! every folder opened stays on the list until it is removed or its
//! directory vanishes. Entries whose directory vanished are silently
//! dropped at load; a vanished entry is rewritten out of the file on the
//! next open.

use std::fs;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

/// The on-disk shape.
#[derive(Debug, Default, Serialize, Deserialize)]
pub struct RecentFile {
    pub entries: Vec<PathBuf>,
}

pub struct RecentStore {
    path: PathBuf,
    entries: Vec<PathBuf>,
}

impl RecentStore {
    /// Load from `cache_dir()/rediff-desktop/recent.json`. A missing or
    /// unreadable file is simply an empty list — recents are a convenience.
    /// Vanished directories are dropped here, never during a render.
    pub fn load() -> Self {
        let Some(dir) = store_dir() else {
            // No cache directory on this platform: recents are off, but
            // the store still behaves (save is a no-op on the empty path).
            return Self {
                path: PathBuf::new(),
                entries: Vec::new(),
            };
        };
        Self::load_at(&dir.join("recent.json"))
    }

    pub(crate) fn load_at(path: &std::path::Path) -> Self {
        let entries = fs::read_to_string(path)
            .ok()
            .and_then(|raw| serde_json::from_str::<RecentFile>(&raw).ok())
            .map_or_else(Vec::new, |file| file.entries)
            .into_iter()
            .filter(|entry| entry.is_dir())
            .collect();
        Self {
            path: path.to_path_buf(),
            entries,
        }
    }

    /// The entries, most recent first. Pure read — rendering never
    /// touches the disk.
    pub fn entries(&self) -> &[PathBuf] {
        &self.entries
    }

    /// Open `path`: move it to the front, drop duplicates, persist. The
    /// list is uncapped — every folder opened stays on it.
    pub fn open(&mut self, path: PathBuf) {
        self.entries.retain(|entry| entry != &path);
        self.entries.insert(0, path);
        self.save();
    }

    /// Forget `path`: drop it from the list and persist. Returns
    /// whether an entry was actually removed — removing something absent
    /// is a no-op that touches nothing on disk.
    pub fn remove(&mut self, path: &Path) -> bool {
        let before = self.entries.len();
        self.entries.retain(|entry| entry.as_path() != path);
        if self.entries.len() == before {
            return false;
        }
        self.save();
        true
    }

    fn save(&self) {
        let Some(parent) = self.path.parent() else {
            // No cache directory on this platform: recents are off.
            return;
        };
        if let Err(err) = fs::create_dir_all(parent) {
            tracing::warn!("the recents directory could not be created: {err}");
            return;
        }
        let file = RecentFile {
            entries: self.entries.clone(),
        };
        match serde_json::to_string_pretty(&file) {
            Ok(raw) => {
                if let Err(err) = fs::write(&self.path, raw) {
                    tracing::warn!("the recents file could not be written: {err}");
                }
            }
            Err(err) => tracing::warn!("the recents list could not be serialized: {err}"),
        }
    }
}

/// `dirs::cache_dir()/rediff-desktop`, created on demand by the writers.
pub fn store_dir() -> Option<PathBuf> {
    dirs::cache_dir().map(|dir| dir.join("rediff-desktop"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn open_moves_to_front_and_dedupes() {
        let mut store = RecentStore {
            path: PathBuf::from("/nonexistent-rediff-desktop/recent.json"),
            entries: vec![],
        };
        for name in ["a", "b", "c", "d", "e", "f"] {
            store.open(PathBuf::from(format!("/repos/{name}")));
        }
        // The list is uncapped: every open stays, most recent first.
        assert_eq!(store.entries.len(), 6);
        assert_eq!(store.entries[0], PathBuf::from("/repos/f"));
        assert_eq!(store.entries[5], PathBuf::from("/repos/a"));

        store.open(PathBuf::from("/repos/c"));
        assert_eq!(store.entries[0], PathBuf::from("/repos/c"));
        assert_eq!(
            store
                .entries
                .iter()
                .filter(|p| *p == &PathBuf::from("/repos/c"))
                .count(),
            1,
            "no duplicates"
        );
        // Re-opening moves the entry to the front without growing the
        // list: it left its old spot and joined the head.
        assert_eq!(store.entries.len(), 6);
    }

    #[test]
    fn remove_drops_the_entry() {
        let mut store = RecentStore {
            path: PathBuf::from("/nonexistent-rediff-desktop/recent.json"),
            entries: vec![PathBuf::from("/repos/a"), PathBuf::from("/repos/b")],
        };
        assert!(store.remove(Path::new("/repos/a")), "present entry drops");
        assert_eq!(store.entries, vec![PathBuf::from("/repos/b")]);
        // Removing something absent is a no-op: no change, nothing written.
        assert!(!store.remove(Path::new("/repos/zzz")));
        assert_eq!(store.entries, vec![PathBuf::from("/repos/b")]);
    }

    #[test]
    fn load_drops_vanished_directories() {
        let dir = tempfile::tempdir().expect("tempdir");
        let real = dir.path().join("real");
        std::fs::create_dir(&real).expect("dir");
        let path = dir.path().join("recent.json");
        std::fs::write(
            &path,
            serde_json::to_string(&RecentFile {
                entries: vec![real.clone(), PathBuf::from("/gone/nope")],
            })
            .expect("serializes"),
        )
        .expect("writes");
        let store = RecentStore::load_at(&path);
        assert_eq!(store.entries().to_vec(), vec![real]);
    }

    #[test]
    fn load_keeps_every_entry_past_the_old_cap() {
        // The list is uncapped: a file holding more than the old five
        // loads whole — only vanished directories are dropped.
        let dir = tempfile::tempdir().expect("tempdir");
        let mut entries = Vec::new();
        for name in ["a", "b", "c", "d", "e", "f", "g", "h"] {
            let real = dir.path().join(name);
            std::fs::create_dir(&real).expect("dir");
            entries.push(real);
        }
        entries.push(PathBuf::from("/gone/nope"));
        let path = dir.path().join("recent.json");
        std::fs::write(
            &path,
            serde_json::to_string(&RecentFile { entries })
                .expect("serializes"),
        )
        .expect("writes");
        let store = RecentStore::load_at(&path);
        // The eight real directories all stand; the vanished one is gone.
        assert_eq!(store.entries().len(), 8);
    }

    #[test]
    fn store_dir_lives_under_the_cache_dir() {
        // Only asserts the shape where the platform provides one.
        if let Some(dir) = store_dir() {
            assert_eq!(
                dir,
                dirs::cache_dir().expect("cache dir").join("rediff-desktop")
            );
        }
    }
}
