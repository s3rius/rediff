//! `--output-dir` mode (§4): non-interactive chunk writing for scripting —
//! `0001-<title>.diff`, `0002-<title>.diff`, … in stack order. The index
//! prefix keeps the names unique even when two chunks share a title.

use std::fs;
use std::path::Path;

use rediff_core::DiffChunk;

use crate::error::CliError;

/// Write every chunk into `dir` in stack order (§4).
pub fn write_chunks(dir: &Path, chunks: &[DiffChunk]) -> Result<(), CliError> {
    fs::create_dir_all(dir)?;
    for (index, chunk) in chunks.iter().enumerate() {
        let slug = slugify(&chunk.title);
        // A title with no alphanumeric character at all still gets a name.
        let slug = if slug.is_empty() { "chunk" } else { &slug };
        let path = dir.join(format!("{:04}-{slug}.diff", index + 1));
        fs::write(&path, &chunk.diff)?;
        tracing::info!("wrote {}", path.display());
    }
    Ok(())
}

/// Filenames from titles (§4): lowercase, dashes, nothing else survives —
/// so no title can smuggle a path separator (or anything else) into the
/// output name. Runs of separators collapse to one dash; leading and
/// trailing separators drop.
pub fn slugify(title: &str) -> String {
    let mut slug = String::new();
    let mut pending_separator = false;
    for c in title.chars().flat_map(char::to_lowercase) {
        if c.is_alphanumeric() {
            if pending_separator && !slug.is_empty() {
                slug.push('-');
            }
            slug.push(c);
            pending_separator = false;
        } else {
            pending_separator = true;
        }
    }
    slug
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn slugs_are_lowercase_dashed_and_path_free() {
        assert_eq!(slugify("Add user validation"), "add-user-validation");
        assert_eq!(slugify("Fix README typo!"), "fix-readme-typo");
        assert_eq!(slugify("  spaced   out  "), "spaced-out");
        assert_eq!(slugify("a/b c\\d"), "a-b-c-d");
        assert_eq!(slugify("///"), "");
        assert_eq!(slugify(""), "");
    }

    #[test]
    fn chunks_land_as_numbered_slugified_diffs() {
        let dir = tempfile::tempdir().expect("tempdir");
        let chunks = vec![
            DiffChunk {
                title: "Add validation".to_owned(),
                diff: "first\n".to_owned(),
                hunk_ids: Vec::new(),
                test_hunks: Vec::new(),
            },
            // Same slug as the first — the index prefix keeps them apart.
            DiffChunk {
                title: "add  validation".to_owned(),
                diff: "second\n".to_owned(),
                hunk_ids: Vec::new(),
                test_hunks: Vec::new(),
            },
            DiffChunk {
                title: "Non-code changes".to_owned(),
                diff: "third\n".to_owned(),
                hunk_ids: Vec::new(),
                test_hunks: Vec::new(),
            },
        ];

        write_chunks(dir.path(), &chunks).expect("written");

        let names: Vec<String> = fs::read_dir(dir.path())
            .expect("read dir")
            .map(|entry| {
                entry
                    .expect("entry")
                    .file_name()
                    .to_string_lossy()
                    .into_owned()
            })
            .collect();
        // read_dir order is unspecified; sort before comparing.
        let mut names = names;
        names.sort();
        assert_eq!(
            names,
            [
                "0001-add-validation.diff",
                "0002-add-validation.diff",
                "0003-non-code-changes.diff",
            ]
        );
        assert_eq!(
            fs::read_to_string(dir.path().join("0001-add-validation.diff")).expect("read"),
            "first\n"
        );
    }

    #[test]
    fn an_empty_stack_writes_no_files() {
        let dir = tempfile::tempdir().expect("tempdir");
        let target = dir.path().join("out");

        write_chunks(&target, &[]).expect("empty write");

        assert!(target.is_dir());
        assert_eq!(fs::read_dir(&target).expect("read").count(), 0);
    }
}
