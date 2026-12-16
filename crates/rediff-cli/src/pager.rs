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
use std::path::{Component, Path};
use std::process::{Command, Stdio};

use tempfile::TempDir;

use crate::error::CliError;
use crate::sections;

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
pub fn view_chunk(repo: &Path, title: &str, diff: &str, pager: Pager) -> Result<(), CliError> {
    let scratch = reconstruct(repo, title, diff)?;
    tracing::debug!(?pager, "viewing chunk {title:?}");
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
/// output is piped through one: `$PAGER` (see [`pager_command`]), else
/// `less -R` for the color passthrough. The chunk stays on screen until the
/// user quits the pager; that quit is the way back to the list. Piped
/// difft runs with `--color always` — through a pipe it cannot see the
/// terminal and would otherwise drop every color.
fn view_difft(scratch: &Path) -> Result<(), CliError> {
    if let Some(mut pager) = resolve_pager(env::var("PAGER").ok(), less_available()) {
        let mut difft = Command::new("difft")
            // Through the pipe difft sees no terminal and drops its
            // colors — but the pager exists precisely to show them on
            // screen, so force them.
            .args(["--color", "always", "before", "after"])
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

/// `$PAGER` wins when set (and not only whitespace); otherwise `less -R`
/// when it is installed; `None` means difft runs unpaged.
fn resolve_pager(pager_env: Option<String>, less_available: bool) -> Option<Command> {
    if let Some(pager) = pager_env.filter(|value| !value.trim().is_empty()) {
        // Unix always has its shell; Windows can come up empty.
        #[cfg(unix)]
        return Some(pager_command(pager));
        #[cfg(windows)]
        return pager_command(pager);
    }
    less_available.then(|| {
        let mut command = Command::new("less");
        command.arg("-R");
        command
    })
}

/// Build the command running `$PAGER`. Unix leans on `sh -c` — the way git
/// runs a configured pager — preserving the pager's full syntax (arguments,
/// quoting).
#[cfg(unix)]
fn pager_command(pager: String) -> Command {
    let mut command = Command::new("sh");
    command.arg("-c").arg(pager);
    command
}

/// Windows has no shell to lean on: first token is the program, the rest
/// are arguments — nothing to run when the pager is only whitespace (which
/// [`resolve_pager`] already filters, belt and braces).
#[cfg(windows)]
fn pager_command(pager: String) -> Option<Command> {
    let mut parts = pager.split_whitespace();
    let program = parts.next()?;
    let mut command = Command::new(program);
    command.args(parts);
    Some(command)
}

fn less_available() -> bool {
    Command::new("less").arg("--version").output().is_ok()
}

/// Rebuild one chunk's before/after trees (§4) in a fresh scratch dir.
fn reconstruct(repo: &Path, title: &str, diff: &str) -> Result<TempDir, CliError> {
    let scratch = tempfile::tempdir()?;
    let before = scratch.path().join("before");
    let after = scratch.path().join("after");
    std::fs::create_dir_all(&before)?;
    std::fs::create_dir_all(&after)?;

    for path in touched_paths(diff) {
        let source = repo.join(path.as_str());
        if source.is_file() {
            copy_file(&source, &after.join(path.as_str()))?;
            copy_file(&source, &before.join(path.as_str()))?;
        }
        // Not on disk ⇒ deleted by the chunk: the reverse apply recreates
        // it in `before/` from the patch alone.
    }

    let patch = scratch.path().join("chunk.diff");
    // Binary sections go first (git aborts the whole patch over their
    // marker files), then the patch meets LF-normalized trees: strip its
    // CRLFs too, so a diff fetched on an `autocrlf` machine still applies
    // byte-for-byte.
    let patch_text = strip_binary_sections(diff).replace("\r\n", "\n");
    std::fs::write(&patch, patch_text)?;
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
            "chunk {title:?} no longer applies to the working tree (changed since \
             the split?): {}",
            stderr.trim()
        )));
    }
    Ok(scratch)
}

fn copy_file(source: &Path, target: &Path) -> Result<(), CliError> {
    if let Some(parent) = target.parent() {
        std::fs::create_dir_all(parent)?;
    }
    // Normalize CRLF to LF on the way in: with `core.autocrlf=true` the
    // working tree carries CRLF while git's diffs carry LF, and `git apply`
    // refuses a patch whose context doesn't match byte-for-byte. Normalizing
    // both trees and the patch makes every combination apply — and the
    // viewer never needs the carriage returns anyway.
    let bytes = std::fs::read(source)?;
    std::fs::write(target, strip_carriage_returns(&bytes))?;
    Ok(())
}

/// Drop the `\r` of every CRLF pair; lone `\r`s (old-Mac line endings,
/// control characters inside a line) stay untouched.
fn strip_carriage_returns(bytes: &[u8]) -> Vec<u8> {
    bytes
        .iter()
        .enumerate()
        .filter(|(index, byte)| !(**byte == b'\r' && bytes.get(*index + 1) == Some(&b'\n')))
        .map(|(_, byte)| *byte)
        .collect()
}

/// The repo-relative paths a chunk's diff touches, in order (§4: the
/// before/after trees mirror them). Headers are read only outside hunks —
/// an added line starting with `++ ` would otherwise masquerade as one.
/// The `a/`- and `b/`-prefixed sides collapse to the one path.
fn touched_paths(diff: &str) -> Vec<String> {
    let mut paths: Vec<String> = Vec::new();
    for section in sections::parse(diff) {
        for line in &section.header {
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
/// side. A path that escapes the repository (`..` or absolute) is refused:
/// the scratch trees join these paths onto their roots, and git never emits
/// such a path for a tracked file — refusing keeps a hand-edited chunk from
/// writing outside the scratch dir.
fn side_path(line: &str, prefix: &str) -> Option<String> {
    let side = line.strip_prefix(prefix)?.trim_end();
    if side == "/dev/null" {
        return None;
    }
    let path = side
        .strip_prefix("a/")
        .or_else(|| side.strip_prefix("b/"))
        .unwrap_or(side);
    if Path::new(path)
        .components()
        .any(|component| matches!(component, Component::ParentDir | Component::RootDir))
    {
        tracing::warn!("refusing diff path `{path}` — it escapes the repository");
        return None;
    }
    Some(path.to_owned())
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
    for section in sections::parse(diff) {
        if section.is_binary() {
            tracing::debug!("binary file section dropped from reconstruction");
            continue;
        }
        out.push_str(&section.text());
    }
    out
}

#[cfg(test)]
mod tests {
    use std::ffi::OsStr;

    use super::*;

    #[test]
    fn pager_prefers_the_env_and_falls_back_to_less() {
        // $PAGER wins…
        let command = resolve_pager(Some("bat --paging=never".to_owned()), true).expect("pager");
        // …run through a shell on Unix (full syntax preserved), first-token
        // split on Windows (no shell to lean on).
        #[cfg(unix)]
        {
            assert_eq!(command.get_program(), OsStr::new("sh"));
            assert_eq!(
                command.get_args().collect::<Vec<_>>(),
                [OsStr::new("-c"), OsStr::new("bat --paging=never")]
            );
        }
        #[cfg(windows)]
        {
            assert_eq!(command.get_program(), OsStr::new("bat"));
            assert_eq!(
                command.get_args().collect::<Vec<_>>(),
                [OsStr::new("--paging=never")]
            );
        }

        // An empty or whitespace-only $PAGER counts as unset: the fallback
        // decides.
        let command = resolve_pager(Some(String::new()), true).expect("falls back to less");
        assert_eq!(command.get_program(), OsStr::new("less"));
        assert!(resolve_pager(Some(String::new()), false).is_none());
        let command = resolve_pager(Some("   ".to_owned()), true).expect("whitespace-only");
        assert_eq!(command.get_program(), OsStr::new("less"));

        // No $PAGER ⇒ less -R when available…
        let command = resolve_pager(None, true).expect("less");
        assert_eq!(command.get_program(), OsStr::new("less"));
        assert_eq!(command.get_args().collect::<Vec<_>>(), [OsStr::new("-R")]);

        // …and difft runs unpaged when it is not.
        assert!(resolve_pager(None, false).is_none());
    }

    #[test]
    fn carriage_returns_go_but_lone_ones_stay() {
        assert_eq!(strip_carriage_returns(b"a\r\nb\n\rc\r"), b"a\nb\n\rc\r");
        assert_eq!(strip_carriage_returns(b""), b"");
        assert_eq!(strip_carriage_returns(b"\r\n"), b"\n");
    }

    #[test]
    fn reconstruct_normalizes_a_crlf_worktree() {
        // The `autocrlf=true` shape: the working-tree file carries CRLF
        // while the patch (as git emits it) carries LF — git apply alone
        // would refuse it.
        let repo = tempfile::tempdir().expect("tempdir");
        std::fs::write(repo.path().join("f.txt"), "new\r\nkeep\r\n").expect("crlf file");

        let diff = "\
diff --git a/f.txt b/f.txt
--- a/f.txt
+++ b/f.txt
@@ -1,2 +1,2 @@
-old
+new
 keep
";

        let scratch = reconstruct(repo.path(), "CRLF", diff).expect("CRLF worktree applies");
        assert_eq!(
            std::fs::read_to_string(scratch.path().join("before/f.txt")).expect("before"),
            "old\nkeep\n",
            "the reverse apply reverted the normalized copy"
        );
        assert_eq!(
            std::fs::read_to_string(scratch.path().join("after/f.txt")).expect("after"),
            "new\nkeep\n"
        );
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
    fn paths_escaping_the_repository_are_refused() {
        // A hand-edited chunk must not write outside the scratch trees:
        // `..` components and absolute paths are refused, good paths ride.
        let diff = "\
diff --git a/../escape.txt b/../escape.txt
--- a/../escape.txt
+++ b/../escape.txt
@@ -1 +1 @@
-a
+b
diff --git a/x.txt b/x.txt
--- /etc/passwd
+++ b/x.txt
@@ -1 +1 @@
-x
+y
diff --git a/ok.txt b/ok.txt
--- a/ok.txt
+++ b/ok.txt
@@ -1 +1 @@
-a
+b
";
        assert_eq!(touched_paths(diff), ["x.txt", "ok.txt"]);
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

        let diff = "\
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
";

        let scratch = reconstruct(repo, "Mixed chunk", diff).expect("reconstruction applies");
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

        let diff = "\
diff --git a/keep.txt b/keep.txt
--- a/keep.txt
+++ b/keep.txt
@@ -1 +1 @@
-old
+new
";

        let err = reconstruct(repo.path(), "Stale", diff).expect_err("apply must fail");
        assert!(err.to_string().contains("no longer applies"), "{err}");
    }
}
