//! Split-result caching: the expensive part of a run — LSP indexing and the
//! LLM pass — is a function of the raw diff and the config. Cache the final
//! stack *and* the structural analysis under a digest of both, and reopening
//! rediff on the same work is instant — and a re-prompt from the review
//! loop reuses the analysis, so it spends only the LLM pass, never the
//! language servers. The diff fetch itself stays unconditional
//! (milliseconds) — it is what the key is computed from.
//!
//! Cache problems are never fatal: a miss, a broken file, or an unwritable
//! directory just means recomputing, with a warning.

use std::fmt::Write as _;
use std::fs;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use rediff_core::{Analysis, DiffChunk, RediffConfig};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::error::CliError;
use crate::xdg;

/// Entries older than this are pruned on every write — the cache is a
/// convenience, not an archive.
const PRUNE_AFTER_SECS: u64 = 30 * 24 * 3600;

#[derive(Serialize, Deserialize)]
struct CacheEntry {
    created_unix: u64,
    /// The chunks verbatim: `DiffChunk` is serde-ready in core, and a
    /// mirror type here would only triple every field change.
    chunks: Vec<DiffChunk>,
    /// The structural analysis behind the chunks, verbatim: a re-prompt
    /// reuses it instead of spawning the language servers again.
    analysis: Analysis,
}

/// Cache-key version: bump whenever the cached shape or the split
/// semantics change, so entries written by an older code shape can never
/// be served for a new one. (v8: entries carry the analysis beside the
/// chunks, so re-prompts skip the LSP pass.)
const KEY_VERSION: &[u8] = b"rediff-cache-v8\n";

/// The cache key: the version, the raw diff, and the whole config — LSP
/// entries, LLM settings, the token gate; any of it can change the result.
pub fn key(raw_diff: &str, config: &RediffConfig) -> String {
    let mut hasher = Sha256::new();
    hasher.update(KEY_VERSION);
    hasher.update(raw_diff.as_bytes());
    hasher.update([0]);
    // Serialization cannot fail for this shape; hitting it would be a bug.
    let config = toml::to_string(config).expect("config serializes to TOML");
    hasher.update(config.as_bytes());
    // A sha256 digest: 64 lowercase hex digits.
    let mut hex = String::with_capacity(64);
    for byte in hasher.finalize() {
        // Writing to a `String` never fails.
        let _ = write!(hex, "{byte:02x}");
    }
    hex
}

/// A cached split result: the stack plus the analysis behind it — the
/// re-prompt in the review loop lives off the analysis half.
pub struct CachedSplit {
    pub chunks: Vec<DiffChunk>,
    pub analysis: Analysis,
}

/// The cached split for `key`, when a healthy one exists.
pub fn load(key: &str) -> Option<CachedSplit> {
    let dir = cache_dir()?;
    let entry = read_entry(&dir.join(format!("{key}.json")))?;
    Some(CachedSplit {
        chunks: entry.chunks,
        analysis: entry.analysis,
    })
}

/// Purge the whole cache directory (`--clean`). A missing directory is
/// simply nothing to purge; a failed removal is a real error — the user
/// asked for the purge.
pub fn clean() -> Result<(), CliError> {
    let Some(dir) = cache_dir() else {
        tracing::info!("no cache directory on this platform — nothing to clean");
        return Ok(());
    };
    match fs::remove_dir_all(&dir) {
        Ok(()) => {
            tracing::info!("purged {}", dir.display());
            Ok(())
        }
        Err(err) if err.kind() == io::ErrorKind::NotFound => {
            tracing::info!("no cache at {} — nothing to clean", dir.display());
            Ok(())
        }
        Err(err) => Err(err.into()),
    }
}

/// Persist `chunks` and the `analysis` behind them under `key`, and prune
/// stale entries. A re-prompted split overwrites the entry: the comment
/// stays out of the key — LLM groupings are non-deterministic anyway, and
/// the latest split is the one the reviewer last saw. Failures are warnings
/// only — a failed write just costs the next run its shortcut.
pub fn store(key: &str, chunks: &[DiffChunk], analysis: &Analysis) {
    let Some(dir) = cache_dir() else {
        return;
    };
    if let Err(err) = fs::create_dir_all(&dir) {
        tracing::warn!("cannot create cache directory {}: {err}", dir.display());
        return;
    }
    let entry = CacheEntry {
        created_unix: now_unix(),
        chunks: chunks.to_vec(),
        analysis: analysis.clone(),
    };
    write_entry(&dir.join(format!("{key}.json")), &entry);
    prune(&dir);
}

/// The XDG cache directory (`~/.cache/rediff`); `None` when the platform
/// cannot provide one — caching is then simply off.
fn cache_dir() -> Option<PathBuf> {
    xdg::project_dirs().map(|dirs| dirs.cache_dir().to_path_buf())
}

fn read_entry(path: &Path) -> Option<CacheEntry> {
    let raw = match fs::read_to_string(path) {
        Ok(raw) => raw,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return None,
        Err(err) => {
            tracing::warn!("cannot read cache {}: {err}", path.display());
            return None;
        }
    };
    match serde_json::from_str(&raw) {
        Ok(entry) => Some(entry),
        Err(err) => {
            tracing::warn!("ignoring corrupt cache {}: {err}", path.display());
            None
        }
    }
}

/// Atomic replace: serialize into a unique temp file in the cache
/// directory, then rename over the target — std's rename replaces
/// atomically on Unix and Windows, so an interrupted or concurrent write
/// can never leave a truncated entry behind. Every failure step just
/// warns; the temp file removes itself when dropped.
fn write_entry(path: &Path, entry: &CacheEntry) {
    let raw = match serde_json::to_string(entry) {
        Ok(raw) => raw,
        Err(err) => {
            tracing::warn!("cannot serialize cache entry: {err}");
            return;
        }
    };
    let Some(dir) = path.parent() else {
        tracing::warn!("cannot determine the cache directory of {}", path.display());
        return;
    };
    let mut tmp = match tempfile::NamedTempFile::new_in(dir) {
        Ok(tmp) => tmp,
        Err(err) => {
            tracing::warn!(
                "cannot create a temp cache file in {}: {err}",
                dir.display()
            );
            return;
        }
    };
    if let Err(err) = tmp.write_all(raw.as_bytes()) {
        tracing::warn!("cannot write temp cache file: {err}");
        return;
    }
    if let Err(err) = fs::rename(tmp.path(), path) {
        tracing::warn!("cannot replace cache {}: {err}", path.display());
    }
}

/// Remove entries older than [`PRUNE_AFTER_SECS`] — and any that no longer
/// parse — housekeeping on every write.
fn prune(dir: &Path) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    let cutoff = now_unix().saturating_sub(PRUNE_AFTER_SECS);
    for entry in entries.flatten() {
        let path = entry.path();
        let stale = fs::read_to_string(&path)
            .ok()
            .and_then(|raw| serde_json::from_str::<CacheEntry>(&raw).ok())
            .is_none_or(|entry| entry.created_unix < cutoff);
        if stale && fs::remove_file(&path).is_ok() {
            tracing::debug!("pruned stale cache entry {}", path.display());
        }
    }
}

fn now_unix() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or_default(|elapsed| elapsed.as_secs())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn config() -> RediffConfig {
        toml::from_str(
            r"
lsp = []

[llm]
api_type = 'openai'
base_url = 'https://example.com/v1'
reasoning = 'medium'
api_key = 'sk-test'
model = 'test-model'

[diffs]
max_tokens = 200000
",
        )
        .expect("valid config")
    }

    fn entry(age_secs: u64) -> CacheEntry {
        CacheEntry {
            created_unix: now_unix().saturating_sub(age_secs),
            chunks: vec![DiffChunk {
                title: "A chunk".to_owned(),
                diff: "diff --git a/f b/f\n".to_owned(),
                hunk_ids: vec![0, 1],
                test_hunks: vec![1],
            }],
            analysis: Analysis {
                candidates: Vec::new(),
            },
        }
    }

    #[test]
    fn the_key_follows_diff_and_config() {
        let config = config();
        let base = key("diff one", &config);
        assert_eq!(base, key("diff one", &config), "stable across calls");
        assert_ne!(base, key("diff two", &config), "a changed diff re-keys");

        let mut other = config;
        other.llm.model = "other-model".to_owned();
        assert_ne!(base, key("diff one", &other), "a changed config re-keys");

        assert_eq!(base.len(), 64);
        assert!(base.chars().all(|c| c.is_ascii_hexdigit()));
    }

    #[test]
    fn entries_round_trip_through_the_file() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("deadbeef.json");

        write_entry(&path, &entry(0));
        assert_eq!(
            fs::read_dir(dir.path()).expect("read dir").count(),
            1,
            "the atomic write leaves no temp file behind"
        );
        let loaded = read_entry(&path).expect("entry");
        assert_eq!(loaded.chunks.len(), 1);
        assert_eq!(loaded.chunks[0].title, "A chunk");
        assert_eq!(loaded.chunks[0].hunk_ids, vec![0, 1]);
        assert_eq!(loaded.chunks[0].test_hunks, vec![1]);
        // The analysis rides along: the re-prompt's LSP shortcut.
        assert_eq!(
            loaded.analysis,
            Analysis {
                candidates: Vec::new()
            }
        );

        // Missing reads as a miss, corrupt reads as a miss too.
        assert!(read_entry(&dir.path().join("nosuchkey.json")).is_none());
        fs::write(&path, "{ not json").expect("overwrite");
        assert!(read_entry(&path).is_none());
    }

    #[test]
    fn the_analysis_round_trips_with_its_symbols() {
        // A populated analysis — candidates, links, touched symbols — must
        // survive the JSON round trip untouched: the re-prompt rebuilds its
        // summaries from the deserialized copy.
        use lsp_types::SymbolKind;
        use rediff_core::{Candidate, HunkRef, HunkSpan, Link, TouchedSymbol};

        let analysis = Analysis {
            candidates: vec![Candidate {
                hunks: vec![HunkRef {
                    id: 3,
                    path: "src/lib.rs".to_owned(),
                    span: HunkSpan {
                        old_start: 4,
                        old_lines: 2,
                        new_start: 4,
                        new_lines: 5,
                    },
                    symbols: vec![TouchedSymbol {
                        name: "run".to_owned(),
                        kind: SymbolKind::FUNCTION,
                        added: false,
                    }],
                }],
                links: vec![Link {
                    from: 3,
                    to: 3,
                    symbol: Some("run".to_owned()),
                    symbol_file: Some("src/lib.rs".to_owned()),
                }],
            }],
        };
        let raw = serde_json::to_string(&analysis).expect("serialize");
        let back: Analysis = serde_json::from_str(&raw).expect("deserialize");
        assert_eq!(back, analysis);
    }

    #[test]
    fn prune_drops_old_and_corrupt_entries_only() {
        let dir = tempfile::tempdir().expect("tempdir");
        let fresh = dir.path().join("fresh.json");
        let old = dir.path().join("old.json");
        let corrupt = dir.path().join("corrupt.json");

        write_entry(&fresh, &entry(0));
        write_entry(&old, &entry(PRUNE_AFTER_SECS + 1));
        fs::write(&corrupt, "nonsense").expect("corrupt");

        prune(dir.path());

        assert!(fresh.is_file(), "fresh entries survive");
        assert!(!old.exists(), "old entries are pruned");
        assert!(!corrupt.exists(), "corrupt entries are pruned");
    }
}
