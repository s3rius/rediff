//! The chunk viewer (§4): `difft` when it is available, otherwise git's own
//! diff viewer. Both run over reconstructed before/after trees in a scratch
//! dir — never against the real working tree (§2, §4).
//!
//! Reconstruction: copy the affected files' final state into `after/`, copy
//! the same files into `before/`, then `git apply -R` the chunk's patch in
//! `before/` — what comes out is the pre-change state. Files missing from
//! disk (deletions) are recreated by the reverse apply from the patch alone;
//! binary files are skipped (git refuses the whole patch over a marker they
//! carry, and there is no structural content to show for them anyway).

use std::env;
use std::path::Path;
use std::process::{Command, Stdio};

use rediff_core::DiffChunk;
use tempfile::TempDir;

use crate::error::CliError;

/// Which viewer opens a chunk (§4): `difft` when it is on PATH, otherwise
/// `git diff --no-index` — git's default diff rendering, pager included.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Pager {
    Difft,
    Git,
}

impl Pager {
    /// Probe once at startup: difft present ⇒ difft, else the git viewer.
    pub fn detect() -> Self {
        if Command::new("difft").arg("--version").output().is_ok() {
            Self::Difft
        } else {
            Self::Git
        }
    }

    /// The viewer command for a scratch dir laid out as `before/` + `after/`.
    /// The caller runs it with the scratch dir as CWD, so path labels stay
    /// short (`before/f.rs` vs `after/f.rs`).
    fn command(self) -> Command {
        match self {
            Self::Difft => {
                let mut command = Command::new("difft");
                command.arg("before").arg("after");
                command
            }
            Self::Git => {
                // --no-ext-diff: the fallback must be git's own rendering,
                // whatever `diff.external` says (§4 hardening spirit).
                let mut command = Command::new("git");
                command.args(["diff", "--no-index", "--no-ext-diff", "before", "after"]);
                command
            }
        }
    }
}

/// Reconstruct the chunk's before/after trees in a scratch dir and open the
/// viewer on them (§4). The scratch dir is discarded when this returns.
pub fn view_chunk(repo: &Path, chunk: &DiffChunk, pager: Pager) -> Result<(), CliError> {
    let scratch = reconstruct(repo, chunk)?;
    tracing::debug!(?pager, "viewing chunk {:?}", chunk.title);
    // A non-zero exit is normal — viewers signal "differences found" that
    // way — so only a spawn failure is an error here.
    match pager {
        // git pages on its own (core.pager / less): that *is* the default
        // git diff viewer, way back included.
        Pager::Git => {
            let status = pager.command().current_dir(scratch.path()).status()?;
            tracing::debug!(%status, "viewer exited");
        }
        Pager::Difft => view_difft(scratch.path())?,
    }
    Ok(())
}

/// difft renders and exits at once — it has no pager of its own — so its
/// output is piped through one: `$PAGER` (run through `sh -c`, the way git
/// itself runs it, since it may carry arguments), else `less -R` for the
/// color passthrough. The chunk stays on screen until the user quits the
/// pager; that quit is the way back to the list.
fn view_difft(scratch: &Path) -> Result<(), CliError> {
    if let Some(mut pager) = resolve_pager(env::var("PAGER").ok(), less_available()) {
        let mut difft = Command::new("difft")
            .args(["before", "after"])
            .current_dir(scratch)
            .stdout(Stdio::piped())
            .spawn()?;
        pager.stdin(difft.stdout.take().expect("stdout was piped"));
        // Spawn the pager before waiting on difft: both run
        // concurrently, so neither can block on a full pipe.
        let mut pager_child = pager.spawn()?;
        let difft_status = difft.wait()?;
        let pager_status = pager_child.wait()?;
        tracing::debug!(%difft_status, %pager_status, "difft and pager exited");
    } else {
        let status = Command::new("difft")
            .args(["before", "after"])
            .current_dir(scratch)
            .status()?;
        tracing::debug!(%status, "difft exited (no pager available)");
    }
    Ok(())
}

/// `$PAGER` wins when set and non-empty; otherwise `less -R` when it is
/// installed; `None` means difft runs unpaged.
fn resolve_pager(pager_env: Option<String>, less_available: bool) -> Option<Command> {
    if let Some(pager) = pager_env.filter(|value| !value.is_empty()) {
        let mut command = Command::new("sh");
        command.arg("-c").arg(pager);
        return Some(command);
    }
    less_available.then(|| {
        let mut command = Command::new("less");
        command.arg("-R");
        command
    })
}

fn less_available() -> bool {
    Command::new("less").arg("--version").output().is_ok()
}

/// Rebuild one chunk's before/after trees (§4) in a fresh scratch dir.
fn reconstruct(repo: &Path, chunk: &DiffChunk) -> Result<TempDir, CliError> {
    let scratch = tempfile::tempdir()?;
    let before = scratch.path().join("before");
    let after = scratch.path().join("after");
    std::fs::create_dir_all(&before)?;
    std::fs::create_dir_all(&after)?;

    for path in touched_paths(&chunk.diff) {
        let source = repo.join(path.as_str());
        if source.is_file() {
            copy_file(&source, &after.join(path.as_str()))?;
            copy_file(&source, &before.join(path.as_str()))?;
        }
        // Not on disk ⇒ deleted by the chunk: the reverse apply recreates
        // it in `before/` from the patch alone.
    }

    let patch = scratch.path().join("chunk.diff");
    std::fs::write(&patch, strip_binary_sections(&chunk.diff))?;
    let output = Command::new("git")
        .arg("-C")
        .arg(&before)
        .arg("apply")
        .args(["-R", "-p1", "--whitespace=nowarn"])
        .arg(&patch)
        .output()?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(CliError::Git(format!(
            "chunk {:?} no longer applies to the working tree (changed since \
             the split?): {}",
            chunk.title,
            stderr.trim()
        )));
    }
    Ok(scratch)
}

fn copy_file(source: &Path, target: &Path) -> Result<(), CliError> {
    if let Some(parent) = target.parent() {
        std::fs::create_dir_all(parent)?;
    }
    std::fs::copy(source, target)?;
    Ok(())
}

/// The repo-relative paths a chunk's diff touches, in order (§4: the
/// before/after trees mirror them). Headers are read only outside hunks —
/// an added line starting with `++ ` would otherwise masquerade as one.
/// The `a/`- and `b/`-prefixed sides collapse to the one path.
fn touched_paths(diff: &str) -> Vec<String> {
    let mut paths: Vec<String> = Vec::new();
    let mut in_hunk = false;
    for line in diff.lines() {
        if line.starts_with("diff --git ") {
            in_hunk = false;
        } else if line.starts_with("@@") {
            in_hunk = true;
        } else if !in_hunk {
            if let Some(path) = side_path(line, "--- ") {
                push_unique(&mut paths, path);
            } else if let Some(path) = side_path(line, "+++ ") {
                push_unique(&mut paths, path);
            }
        }
    }
    paths
}

/// One `--- `/`+++ ` header side as a repo-relative path, or `None` for
/// `/dev/null` — additions and deletions carry the real path on the other
/// side.
fn side_path(line: &str, prefix: &str) -> Option<String> {
    let side = line.strip_prefix(prefix)?.trim_end();
    if side == "/dev/null" {
        return None;
    }
    Some(
        side.strip_prefix("a/")
            .or_else(|| side.strip_prefix("b/"))
            .unwrap_or(side)
            .to_owned(),
    )
}

fn push_unique(paths: &mut Vec<String>, path: String) {
    if !paths.contains(&path) {
        paths.push(path);
    }
}

/// The chunk's patch minus binary-file sections: git aborts the whole patch
/// when a `Binary files … differ` marker names a file the scratch tree
/// doesn't carry, and one bad section would sink the entire reverse apply.
fn strip_binary_sections(diff: &str) -> String {
    let mut out = String::new();
    let mut section = String::new();
    for line in diff.lines() {
        if line.starts_with("diff --git ") && !section.is_empty() {
            flush_section(&mut out, &section);
            section.clear();
        }
        section.push_str(line);
        section.push('\n');
    }
    flush_section(&mut out, &section);
    out
}

fn flush_section(out: &mut String, section: &str) {
    if section
        .lines()
        .any(|line| line.starts_with("Binary files "))
    {
        tracing::debug!("binary file section dropped from reconstruction");
    } else {
        out.push_str(section);
    }
}

#[cfg(test)]
mod tests {
    use std::ffi::OsStr;

    use super::*;

    #[test]
    fn pager_prefers_the_env_and_falls_back_to_less() {
        // $PAGER wins, run through `sh -c` (it may carry arguments).
        let command = resolve_pager(Some("bat --paging=never".to_owned()), true).expect("pager");
        assert_eq!(command.get_program(), OsStr::new("sh"));
        assert_eq!(
            command.get_args().collect::<Vec<_>>(),
            [OsStr::new("-c"), OsStr::new("bat --paging=never")]
        );

        // An empty $PAGER counts as unset: the fallback decides.
        let command = resolve_pager(Some(String::new()), true).expect("falls back to less");
        assert_eq!(command.get_program(), OsStr::new("less"));
        assert!(resolve_pager(Some(String::new()), false).is_none());

        // No $PAGER ⇒ less -R when available…
        let command = resolve_pager(None, true).expect("less");
        assert_eq!(command.get_program(), OsStr::new("less"));
        assert_eq!(command.get_args().collect::<Vec<_>>(), [OsStr::new("-R")]);

        // …and difft runs unpaged when it is not.
        assert!(resolve_pager(None, false).is_none());
    }

    #[test]
    fn touched_paths_reads_headers_and_ignores_hunk_content() {
        let diff = "\
diff --git a/src/x.rs b/src/x.rs
--- a/src/x.rs
+++ b/src/x.rs
@@ -1 +1 @@
-old
+++ fake
diff --git a/new.txt b/new.txt
new file mode 100644
--- /dev/null
+++ b/new.txt
@@ -0,0 +1 @@
+added
diff --git a/gone.txt b/gone.txt
deleted file mode 100644
--- a/gone.txt
+++ /dev/null
@@ -1 +0,0 @@
-gone
";
        assert_eq!(
            touched_paths(diff),
            ["src/x.rs", "new.txt", "gone.txt"],
            "headers outside hunks count; the `+++ fake` content line does not"
        );
    }

    #[test]
    fn strip_binary_sections_keeps_text_sections_applyable() {
        let diff = "\
diff --git a/t.txt b/t.txt
--- a/t.txt
+++ b/t.txt
@@ -1 +1 @@
-text
+text changed
diff --git a/bin.dat b/bin.dat
index 1234567..89abcde 100644
Binary files a/bin.dat and b/bin.dat differ
diff --git a/other.txt b/other.txt
--- a/other.txt
+++ b/other.txt
@@ -1 +1 @@
-a
+b
";
        assert_eq!(
            strip_binary_sections(diff),
            "\
diff --git a/t.txt b/t.txt
--- a/t.txt
+++ b/t.txt
@@ -1 +1 @@
-text
+text changed
diff --git a/other.txt b/other.txt
--- a/other.txt
+++ b/other.txt
@@ -1 +1 @@
-a
+b
"
        );
        // An all-binary diff strips to nothing.
        let only_binary = "\
diff --git a/bin.dat b/bin.dat
Binary files a/bin.dat and b/bin.dat differ
";
        assert_eq!(strip_binary_sections(only_binary), "");
    }

    #[test]
    fn reconstruct_builds_before_and_after_trees() {
        let repo = tempfile::tempdir().expect("tempdir");
        let repo = repo.path();
        // keep.txt: modified (final state on disk). added.txt: brand new
        // (on disk). gone.txt: deleted (not on disk).
        std::fs::write(repo.join("keep.txt"), "new\n").expect("keep");
        std::fs::write(repo.join("added.txt"), "added\n").expect("added");

        let chunk = DiffChunk {
            title: "Mixed chunk".to_owned(),
            diff: "\
diff --git a/keep.txt b/keep.txt
--- a/keep.txt
+++ b/keep.txt
@@ -1 +1 @@
-old
+new
diff --git a/added.txt b/added.txt
new file mode 100644
--- /dev/null
+++ b/added.txt
@@ -0,0 +1 @@
+added
diff --git a/gone.txt b/gone.txt
deleted file mode 100644
--- a/gone.txt
+++ /dev/null
@@ -1 +0,0 @@
-gone
diff --git a/bin.dat b/bin.dat
Binary files a/bin.dat and b/bin.dat differ
"
            .to_owned(),
        };

        let scratch = reconstruct(repo, &chunk).expect("reconstruction applies");
        let before = scratch.path().join("before");
        let after = scratch.path().join("after");

        // The reverse apply reverted keep.txt in `before/` only.
        assert_eq!(
            std::fs::read_to_string(before.join("keep.txt")).expect("before keep"),
            "old\n"
        );
        assert_eq!(
            std::fs::read_to_string(after.join("keep.txt")).expect("after keep"),
            "new\n"
        );
        // The addition: final state in `after/`, gone from `before/`
        // (the reverse apply deleted it).
        assert!(after.join("added.txt").is_file());
        assert!(!before.join("added.txt").exists());
        // The deletion: the reverse apply recreated it in `before/`.
        assert_eq!(
            std::fs::read_to_string(before.join("gone.txt")).expect("before gone"),
            "gone\n"
        );
        assert!(!after.join("gone.txt").exists());
        // The binary file stays out of both trees entirely.
        assert!(!before.join("bin.dat").exists());
        assert!(!after.join("bin.dat").exists());
    }

    #[test]
    fn reconstruct_surfaces_a_chunk_that_no_longer_applies() {
        let repo = tempfile::tempdir().expect("tempdir");
        // keep.txt on disk no longer matches the patch's new side.
        std::fs::write(repo.path().join("keep.txt"), "drifted\n").expect("keep");

        let chunk = DiffChunk {
            title: "Stale".to_owned(),
            diff: "\
diff --git a/keep.txt b/keep.txt
--- a/keep.txt
+++ b/keep.txt
@@ -1 +1 @@
-old
+new
"
            .to_owned(),
        };

        let err = reconstruct(repo.path(), &chunk).expect_err("apply must fail");
        assert!(err.to_string().contains("no longer applies"), "{err}");
    }
}
