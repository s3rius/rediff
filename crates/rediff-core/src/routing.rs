//! File routing (PLAN.md §7 step 3): which files the LSP analysis flow sees,
//! and which land in the mechanical `Non-code changes` bucket.
//!
//! A file is **supported** when an `[[lsp]]` entry matches its filetype *and*
//! one of the entry's `root_markers` resolves within the repo — the marker's
//! directory becomes the language server's root. Everything else (binary,
//! no filetype match, unresolvable root, or no hunks at all) is mechanical.
//! Whole-file deletions of supported files form their own candidate-flow
//! bucket: they never get queried (§7 step 4 — no post-change content to
//! resolve against), but they do reach the LLM as standalone candidates.

use std::path::{Path, PathBuf};

use crate::config::{LspConfig, RediffConfig};
use crate::parse::{FileChange, ParsedDiff, ParsedFile};

/// Why a file landed in the mechanical bucket (§7 step 3).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MechanicalReason {
    /// git reported only a binary marker.
    Binary,
    /// No hunks exist (mode-only change, empty new file): the LLM contract
    /// assigns *hunks* (§9), so a hunkless file can't participate.
    NoHunks,
    /// No `[[lsp]]` entry matches the file's filetype.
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
    /// Whole-file deletion: candidate flow, never queried (§7 step 4).
    Deletion,
    /// Mechanical `Non-code changes` bucket — always last in the stack,
    /// excluded from analysis and the LLM call entirely (§7 step 3).
    Mechanical(MechanicalReason),
}

/// Extension → Neovim-style filetype (§6 `filetypes`). The table grows as
/// servers are added (§8: rust-analyzer first).
const FILETYPES: &[(&str, &str)] = &[("rs", "rust")];

/// Route every file of `diff`, keeping input order.
pub fn route_files(config: &RediffConfig, diff: &ParsedDiff, repo: &Path) -> Vec<FileRoute> {
    diff.files
        .iter()
        .map(|file| route_file(config, file, repo))
        .collect()
}

fn route_file(config: &RediffConfig, file: &ParsedFile, repo: &Path) -> FileRoute {
    if file.binary {
        return FileRoute::Mechanical(MechanicalReason::Binary);
    }
    if file.hunks.is_empty() {
        return FileRoute::Mechanical(MechanicalReason::NoHunks);
    }

    let Some(filetype) = filetype_of(&file.path) else {
        return FileRoute::Mechanical(MechanicalReason::NoFiletype);
    };
    let Some((entry, lsp)) = config
        .lsp
        .iter()
        .enumerate()
        .find(|(_, entry)| entry.filetypes.iter().any(|ft| ft == filetype))
    else {
        return FileRoute::Mechanical(MechanicalReason::NoFiletype);
    };

    // Deletions are never queried (§7 step 4), so root resolution would be
    // pointless — and the file's directories may not even exist anymore.
    if file.change == FileChange::Deleted {
        return FileRoute::Deletion;
    }

    find_root(repo, &file.path, lsp).map_or(FileRoute::Mechanical(MechanicalReason::NoRootMarker), |root| {
        FileRoute::Analyzed { entry, root }
    })
}

/// The filetype of a repo-relative path, from its extension. Dotfiles
/// (`.gitignore`) carry no extension.
fn filetype_of(path: &str) -> Option<&'static str> {
    let name = match path.rsplit_once('/') {
        Some((_, last)) => last,
        None => path,
    };
    let (stem, extension) = name.rsplit_once('.')?;
    if stem.is_empty() {
        // Dotfile: everything after the leading dot is the name.
        return None;
    }
    FILETYPES
        .iter()
        .find(|(ext, _)| *ext == extension)
        .map(|(_, filetype)| *filetype)
}

/// Walk from the file's directory up to (and including) the repo root,
/// looking for a directory that holds any of the entry's `root_markers`.
/// The nearest hit wins — the most specific project root. Missing
/// directories (deleted files, broken symlinks) are skipped quietly.
fn find_root(repo: &Path, file_path: &str, entry: &LspConfig) -> Option<PathBuf> {
    let parent = Path::new(file_path).parent()?;
    let mut dir = repo.join(parent);
    loop {
        if entry
            .root_markers
            .iter()
            .any(|marker| dir.join(marker).exists())
        {
            return Some(dir);
        }
        if dir == repo {
            return None;
        }
        dir = dir.parent()?.to_path_buf();
    }
}

#[cfg(test)]
mod tests {
    use tempfile::TempDir;

    use super::*;
    use crate::config::{DiffsConfig, LlmConfig, ApiType, Reasoning};
    use crate::parse::{HunkLine, ParsedHunk};

    fn config(markers: &[&str]) -> RediffConfig {
        RediffConfig {
            llm: LlmConfig {
                api_type: ApiType::OpenAi,
                base_url: "https://example.com".to_string(),
                reasoning: Reasoning::Medium,
                api_key: "test".to_string(),
                model: "test-model".to_string(),
            },
            diffs: DiffsConfig { max_tokens: None },
            lsp: vec![LspConfig {
                cmd: vec!["rust-analyzer".to_string()],
                filetypes: vec!["rust".to_string()],
                root_markers: markers.iter().map(ToString::to_string).collect(),
            }],
        }
    }

    fn hunk(id: usize) -> ParsedHunk {
        ParsedHunk {
            id,
            old_start: 1,
            old_lines: 1,
            new_start: 1,
            new_lines: 1,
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
    fn filetype_comes_from_the_extension() {
        assert_eq!(filetype_of("src/main.rs"), Some("rust"));
        assert_eq!(filetype_of("main.rs"), Some("rust"));
        assert_eq!(filetype_of("docs/guide.md"), None);
        assert_eq!(filetype_of(".gitignore"), None);
        assert_eq!(filetype_of("archive.tar.gz"), None);
        assert_eq!(filetype_of("noextension"), None);
    }

    #[test]
    fn routing_buckets() {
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

        let routes = route_files(&config(&["Cargo.toml"]), &diff, repo);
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

    #[test]
    fn unresolvable_root_is_mechanical() {
        let dir = TempDir::new().expect("temp dir");
        let repo = dir.path();
        std::fs::create_dir_all(repo.join("src")).expect("dirs");

        let diff = ParsedDiff {
            files: vec![file("src/main.rs", FileChange::Modified, vec![hunk(0)])],
        };
        // No Makefile anywhere in the repo.
        let routes = route_files(&config(&["Makefile"]), &diff, repo);
        assert_eq!(routes, vec![FileRoute::Mechanical(MechanicalReason::NoRootMarker)]);

        // …but with Cargo.toml present it resolves.
        std::fs::write(repo.join("Cargo.toml"), "[workspace]\n").expect("marker");
        let routes = route_files(&config(&["Cargo.toml"]), &diff, repo);
        assert_eq!(
            routes,
            vec![FileRoute::Analyzed {
                entry: 0,
                root: repo.to_path_buf(),
            }]
        );
    }

    #[test]
    fn deleted_files_skip_root_resolution() {
        let dir = TempDir::new().expect("temp dir");
        let repo = dir.path();
        // No markers at all — yet the deletion of a supported file still
        // reaches the candidate flow (it's never queried, so no root is
        // needed).
        let diff = ParsedDiff {
            files: vec![file("src/gone.rs", FileChange::Deleted, vec![hunk(0)])],
        };
        let routes = route_files(&config(&["Cargo.toml"]), &diff, repo);
        assert_eq!(routes, vec![FileRoute::Deletion]);
    }
}