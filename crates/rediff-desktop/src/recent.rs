//! Recent project directories (§5.5): `recent.json` under
//! `dirs::cache_dir()/rediff-desktop/`, most-recent-first, capped at five.
//! Entries whose directory vanished are silently dropped when the list is
//! rendered — and rewritten out of the file.

use std::fs;
use std::path::PathBuf;

use serde::{Deserialize, Serialize};

/// The on-disk shape.
#[derive(Debug, Default, Serialize, Deserialize)]
pub struct RecentFile {
    pub entries: Vec<PathBuf>,
}

/// Most-recent-first, at most [`MAX_RECENT`] entries.
pub const MAX_RECENT: usize = 5;

pub struct RecentStore {
    path: PathBuf,
    entries: Vec<PathBuf>,
}

impl RecentStore {
    /// Load from `cache_dir()/rediff-desktop/recent.json`. A missing or
    /// unreadable file is simply an empty list — recents are a convenience.
    pub fn load() -> Self {
        let Some(dir) = store_dir() else {
            // No cache directory on this platform: recents are off, but
            // the store still behaves (save is a no-op on the empty path).
            return Self {
                path: PathBuf::new(),
                entries: Vec::new(),
            };
        };
        let path = dir.join("recent.json");
        let entries = fs::read_to_string(&path)
            .ok()
            .and_then(|raw| serde_json::from_str::<RecentFile>(&raw).ok())
            .map_or_else(Vec::new, |file| file.entries)
            .into_iter()
            .take(MAX_RECENT)
            .collect();
        Self { path, entries }
    }

    /// The entries that still exist on disk, most recent first. Dropped
    /// entries are rewritten out of the file when any vanish.
    pub fn visible(&mut self) -> &[PathBuf] {
        let before = self.entries.len();
        self.entries.retain(|path| path.is_dir());
        if self.entries.len() != before {
            self.save();
        }
        &self.entries
    }

    /// Open `path`: move it to the front, drop duplicates, cap at five,
    /// persist.
    pub fn open(&mut self, path: PathBuf) {
        self.entries.retain(|entry| entry != &path);
        self.entries.insert(0, path);
        self.entries.truncate(MAX_RECENT);
        self.save();
    }

    fn save(&self) {
        let Some(parent) = self.path.parent() else {
            return;
        };
        if fs::create_dir_all(parent).is_err() {
            return;
        }
        let file = RecentFile {
            entries: self.entries.clone(),
        };
        if let Ok(raw) = serde_json::to_string_pretty(&file) {
            let _ = fs::write(&self.path, raw);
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
    fn open_moves_to_front_dedupes_and_caps() {
        let mut store = RecentStore {
            path: PathBuf::from("/nonexistent-rediff-desktop/recent.json"),
            entries: vec![],
        };
        for name in ["a", "b", "c", "d", "e", "f"] {
            store.open(PathBuf::from(format!("/repos/{name}")));
        }
        // Six opens, five slots: the oldest fell off the back.
        assert_eq!(store.entries.len(), MAX_RECENT);
        assert_eq!(store.entries[0], PathBuf::from("/repos/f"));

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
    }

    #[test]
    fn store_dir_lives_under_the_cache_dir() {
        // Only asserts the shape where the platform provides one.
        if let Some(dir) = store_dir() {
            assert_eq!(dir, dirs::cache_dir().expect("cache dir").join("rediff-desktop"));
        }
    }
}