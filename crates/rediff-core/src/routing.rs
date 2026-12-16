//! File routing: which files the LSP analysis flow sees, and which land in
//! the mechanical `Non-code changes` bucket.
//!
//! A file is **supported** when an `[[lsp]]` entry matches its filetype *and*
//! one of the entry's `root_markers` resolves within the repo — the marker's
//! directory becomes the language server's root. Everything else (binary,
//! no filetype match, unresolvable root, or no hunks at all) is mechanical.
//! Whole-file deletions of supported files form their own candidate-flow
//! bucket: they never get queried — no post-change content to resolve
//! against — but they do reach the LLM as standalone candidates.

use std::path::{Path, PathBuf};

use crate::config::{LspConfig, RediffConfig};
use crate::parse::{FileChange, ParsedDiff, ParsedFile};

/// Why a file landed in the mechanical bucket.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MechanicalReason {
    /// git reported only a binary marker.
    Binary,
    /// No hunks exist (mode-only change, empty new file): the LLM contract
    /// assigns *hunks*, so a hunkless file can't participate.
    NoHunks,
    /// The file's extension matches no `[[lsp]]` entry's `filetypes`.
    NoFiletype,
    /// Filetype matched, but no `root_markers` anchor resolves within the
    /// repo.
    NoRootMarker,
}

/// Where a file goes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FileRoute {
    /// Analyzed through the matched entry's language server, rooted at
    /// `root` (the nearest ancestor directory holding a `root_marker`).
    Analyzed { entry: usize, root: PathBuf },
    /// Whole-file deletion: candidate flow, never queried.
    Deletion,
    /// Mechanical `Non-code changes` bucket — always last in the stack,
    /// excluded from analysis and the LLM call entirely.
    Mechanical(MechanicalReason),
}

impl FileRoute {
    /// True when the file's hunks enter the candidate flow — analyzed
    /// through a language server, or a whole-file deletion; mechanical
    /// files never do.
    pub const fn enters_candidate_flow(&self) -> bool {
        matches!(self, Self::Analyzed { .. } | Self::Deletion)
    }
}

/// Route every file of `diff`, keeping input order.
pub async fn route_files(config: &RediffConfig, diff: &ParsedDiff, repo: &Path) -> Vec<FileRoute> {
    let mut routes = Vec::with_capacity(diff.files.len());
    for file in &diff.files {
        routes.push(route_file(config, file, repo).await);
    }
    routes
}

async fn route_file(config: &RediffConfig, file: &ParsedFile, repo: &Path) -> FileRoute {
    if file.binary {
        return FileRoute::Mechanical(MechanicalReason::Binary);
    }
    if file.hunks.is_empty() {
        return FileRoute::Mechanical(MechanicalReason::NoHunks);
    }

    let Some(extension) = extension_of(&file.path) else {
        return FileRoute::Mechanical(MechanicalReason::NoFiletype);
    };
    let Some((entry, lsp)) = config
        .lsp
        .iter()
        .enumerate()
        .find(|(_, entry)| entry.filetypes.iter().any(|ft| ft == extension))
    else {
        return FileRoute::Mechanical(MechanicalReason::NoFiletype);
    };

    // Deletions are never queried, so root resolution would be pointless —
    // and the file's directories may not even exist anymore.
    if file.change == FileChange::Deleted {
        return FileRoute::Deletion;
    }

    find_root(repo, &file.path, lsp).await.map_or(
        FileRoute::Mechanical(MechanicalReason::NoRootMarker),
        |root| FileRoute::Analyzed { entry, root },
    )
}

/// The filetype of a repo-relative path — its extension, verbatim: config
/// `filetypes` *are* extensions (`rs`, `py`), matched directly, no
/// language-name bridging. Dotfiles (`.gitignore`) carry no extension.
/// `pub` inside the private `routing` module: crate-internal by the
/// module gate.
pub fn extension_of(path: &str) -> Option<&str> {
    let name = match path.rsplit_once('/') {
        Some((_, last)) => last,
        None => path,
    };
    let (stem, extension) = name.rsplit_once('.')?;
    if stem.is_empty() {
        // Dotfile: everything after the leading dot is the name.
        return None;
    }
    Some(extension)
}

/// Walk from the file's directory up to (and including) the repo root,
/// looking for a directory that holds any of the entry's `root_markers`.
/// The nearest hit wins — the most specific project root. Missing
/// directories (deleted files, broken symlinks) are skipped quietly.
async fn find_root(repo: &Path, file_path: &str, entry: &LspConfig) -> Option<PathBuf> {
    let parent = Path::new(file_path).parent()?;
    let mut dir = repo.join(parent);
    loop {
        for marker in &entry.root_markers {
            // Unreadable directories skip quietly, matching `Path::exists`.
            if tokio::fs::try_exists(dir.join(marker))
                .await
                .unwrap_or(false)
            {
                return Some(dir);
            }
        }
        if dir == repo {
            return None;
        }
        dir = dir.parent()?.to_path_buf();
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use tempfile::TempDir;

    use super::*;
    use crate::parse::{HunkLine, HunkSpan, ParsedHunk};
    use crate::testutil::config as base_config;

    fn config(markers: &[&str]) -> RediffConfig {
        let mut config = base_config();
        config.lsp = vec![LspConfig {
            cmd: vec!["rust-analyzer".to_string()],
            filetypes: vec!["rs".to_string()],
            root_markers: markers.iter().map(ToString::to_string).collect(),
            language_ids: BTreeMap::new(),
        }];
        config
    }

    fn hunk(id: usize) -> ParsedHunk {
        ParsedHunk {
            id,
            span: HunkSpan {
                old_start: 1,
                old_lines: 1,
                new_start: 1,
                new_lines: 1,
            },
            context: None,
            lines: vec![HunkLine::Insert("x\n".to_string())],
            raw: String::new(),
        }
    }

    fn file(path: &str, change: FileChange, hunks: Vec<ParsedHunk>) -> ParsedFile {
        let (old_path, binary) = match change {
            FileChange::Renamed => (Some("old/path".to_string()), false),
            _ => (None, false),
        };
        ParsedFile {
            change,
            path: path.to_string(),
            old_path,
            binary,
            header: String::new(),
            hunks,
        }
    }

    #[test]
    fn the_filetype_is_the_extension_itself() {
        assert_eq!(extension_of("src/main.rs"), Some("rs"));
        assert_eq!(extension_of("main.rs"), Some("rs"));
        assert_eq!(extension_of("app/views.py"), Some("py"));
        assert_eq!(extension_of("src/index.ts"), Some("ts"));
        assert_eq!(extension_of("docs/guide.md"), Some("md"));
        // Double extensions: the last one is *the* extension — whether it
        // matches is the config's call, not a table's.
        assert_eq!(extension_of("archive.tar.gz"), Some("gz"));
        // Dotfiles carry no extension.
        assert_eq!(extension_of(".gitignore"), None);
        assert_eq!(extension_of("noextension"), None);
    }

    #[tokio::test]
    async fn routing_buckets() {
        let dir = TempDir::new().expect("temp dir");
        let repo = dir.path();
        // Root marker + a nested crate with its own marker.
        std::fs::write(repo.join("Cargo.toml"), "[workspace]\n").expect("root marker");
        std::fs::create_dir_all(repo.join("nested/src")).expect("nested dirs");
        std::fs::write(repo.join("nested/Cargo.toml"), "[package]\n").expect("nested marker");

        let diff = ParsedDiff {
            files: vec![
                // src/main.rs → nearest marker is the repo root.
                file("src/main.rs", FileChange::Modified, vec![hunk(0)]),
                // nested/src/lib.rs → the nested marker wins (most specific).
                file("nested/src/lib.rs", FileChange::Modified, vec![hunk(1)]),
                // Whole-file deletion of a supported type: candidate flow, never queried.
                file("src/gone.rs", FileChange::Deleted, vec![hunk(2)]),
                // No filetype match.
                file("docs/guide.md", FileChange::Modified, vec![hunk(3)]),
                // Dotfile: no extension, no filetype.
                file(".gitignore", FileChange::Modified, vec![hunk(4)]),
                // Hunkless (empty new file).
                file("src/empty.rs", FileChange::Created, vec![]),
                // Binary.
                {
                    let mut bin = file("data/blob.rs", FileChange::Modified, vec![hunk(5)]);
                    bin.binary = true;
                    bin
                },
                // Deleted unsupported type: mechanical, not a deletion candidate.
                file("docs/gone.md", FileChange::Deleted, vec![hunk(6)]),
            ],
        };

        let routes = route_files(&config(&["Cargo.toml"]), &diff, repo).await;
        assert_eq!(
            routes,
            vec![
                FileRoute::Analyzed {
                    entry: 0,
                    root: repo.to_path_buf(),
                },
                FileRoute::Analyzed {
                    entry: 0,
                    root: repo.join("nested"),
                },
                FileRoute::Deletion,
                FileRoute::Mechanical(MechanicalReason::NoFiletype),
                FileRoute::Mechanical(MechanicalReason::NoFiletype),
                FileRoute::Mechanical(MechanicalReason::NoHunks),
                FileRoute::Mechanical(MechanicalReason::Binary),
                FileRoute::Mechanical(MechanicalReason::NoFiletype),
            ]
        );
    }

    #[tokio::test]
    async fn unresolvable_root_is_mechanical() {
        let dir = TempDir::new().expect("temp dir");
        let repo = dir.path();
        std::fs::create_dir_all(repo.join("src")).expect("dirs");

        let diff = ParsedDiff {
            files: vec![file("src/main.rs", FileChange::Modified, vec![hunk(0)])],
        };
        // No Makefile anywhere in the repo.
        let routes = route_files(&config(&["Makefile"]), &diff, repo).await;
        assert_eq!(
            routes,
            vec![FileRoute::Mechanical(MechanicalReason::NoRootMarker)]
        );

        // …but with Cargo.toml present it resolves.
        std::fs::write(repo.join("Cargo.toml"), "[workspace]\n").expect("marker");
        let routes = route_files(&config(&["Cargo.toml"]), &diff, repo).await;
        assert_eq!(
            routes,
            vec![FileRoute::Analyzed {
                entry: 0,
                root: repo.to_path_buf(),
            }]
        );
    }

    #[tokio::test]
    async fn deleted_files_skip_root_resolution() {
        // No markers at all — yet the deletion of a supported file still
        // reaches the candidate flow (it's never queried, so no root is
        // needed).
        let dir = TempDir::new().expect("temp dir");
        let repo = dir.path();
        let diff = ParsedDiff {
            files: vec![file("src/gone.rs", FileChange::Deleted, vec![hunk(0)])],
        };
        let routes = route_files(&config(&["Cargo.toml"]), &diff, repo).await;
        assert_eq!(routes, vec![FileRoute::Deletion]);
    }
}
