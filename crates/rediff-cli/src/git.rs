//! The git operations the CLI owns — all via shelling out to the `git`
//! binary, no git crate.
//!
//! The worktree helpers are the only writes: one run materializes its
//! `to` ref in a detached worktree under the temp directory — the user's
//! workspace and HEAD are never touched — and the worktree goes away when
//! the run ends.

use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{SystemTime, UNIX_EPOCH};

/// A git failure with everything the user can act on: what was attempted
/// and git's own stderr.
#[derive(Debug, Clone)]
pub struct GitError {
    message: String,
}

impl GitError {
    fn new(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
        }
    }
}

impl std::fmt::Display for GitError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for GitError {}

/// Run git in `repo`, returning trimmed stdout on success. Failure carries
/// git's stderr (or the spawn error) into the message.
fn git(repo: &Path, args: &[&str]) -> Result<String, GitError> {
    let output = Command::new("git")
        .arg("-C")
        .arg(repo)
        .args(args)
        .output()
        .map_err(|err| GitError::new(format!("cannot run git: {err}")))?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr).trim().to_owned();
        return Err(GitError::new(if stderr.is_empty() {
            format!("git {} failed", args.join(" "))
        } else {
            stderr
        }));
    }
    Ok(String::from_utf8_lossy(&output.stdout).trim().to_owned())
}

/// The repository root of `dir`: `git rev-parse --show-toplevel`. Failure
/// doubles as the "is this a git repository?" check.
pub fn repo_root(dir: &Path) -> Result<PathBuf, GitError> {
    Ok(PathBuf::from(
        git(dir, &["rev-parse", "--show-toplevel"])?.trim(),
    ))
}

/// A reference must not open with `-`: git would read it as one of its own
/// options instead of the argument it is. The refs reach here from the
/// command line, so the guard is cheap hardening, not a formality.
fn ensure_ref(reference: &str) -> Result<(), GitError> {
    if reference.starts_with('-') {
        return Err(GitError::new(format!(
            "the git reference `{reference}` must not start with `-`"
        )));
    }
    Ok(())
}

/// A reference as the commit it names: `git rev-parse --verify <ref>`.
///
/// Resolution must happen in the main workspace, not in a run's worktree:
/// refs are shared, but `HEAD` is not — inside a worktree it names
/// whatever that worktree holds detached, not the user's checkout. A
/// missing ref fails here with git's own wording.
pub fn resolve_ref(repo: &Path, reference: &str) -> Result<String, GitError> {
    ensure_ref(reference)?;
    git(repo, &["rev-parse", "--verify", reference])
}

/// The prefix every rediff worktree directory carries — it tells a run's
/// leftovers apart from anything else sharing the temp directory.
const WORKTREE_PREFIX: &str = "rediff-";

/// Materialize `rev` in a fresh detached worktree under the system temp
/// directory: `git worktree add --detach <temp>/rediff-<pid>-<nanos> <rev>`.
///
/// Detached means no branch is created — `refs/heads` is untouched — and
/// git's "already checked out" guard cannot fire: a branch sitting in the
/// main workspace still gets its commit materialized here. What lands on
/// disk is the rev's tree and nothing else: the main workspace's untracked
/// and ignored files stay behind.
///
/// The caller owns removal ([`worktree_remove`]); a run that ends badly
/// leaves the directory behind.
pub fn worktree_add_detached(repo: &Path, rev: &str) -> Result<PathBuf, GitError> {
    ensure_ref(rev)?;
    // The name carries the pid and the current nanoseconds: unique across
    // processes and runs alike. The exists-check plus retry covers the
    // vanishingly rare collision.
    for _ in 0..8 {
        let path = candidate_worktree_path();
        if path.exists() {
            continue;
        }
        let path_str = path.to_string_lossy().into_owned();
        match git(repo, &["worktree", "add", "--detach", &path_str, rev]) {
            Ok(_) => return Ok(path),
            Err(err) => {
                // Lost the race for the name: the path exists now even
                // though it did not a moment ago. The retry keys on
                // that — git's own wording for the refusal is
                // translated, and matching it would break the retry in
                // every locale but English.
                if path.exists() {
                    continue;
                }
                return Err(err);
            }
        }
    }
    Err(GitError::new(
        "could not find a free temporary worktree path",
    ))
}

/// The next candidate worktree path: the system temp directory, prefixed
/// and stamped with the pid and the current nanoseconds.
fn candidate_worktree_path() -> PathBuf {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or_default(|since| since.as_nanos());
    std::env::temp_dir().join(format!("{WORKTREE_PREFIX}{}-{nanos:x}", std::process::id()))
}

/// Remove a [`worktree_add_detached`] worktree: its directory and its
/// administrative entry. `--force` because the run may have left writes
/// inside (LSP caches and the like) — rediff owns the directory outright.
pub fn worktree_remove(repo: &Path, path: &Path) -> Result<(), GitError> {
    let path_str = path.to_string_lossy().into_owned();
    git(repo, &["worktree", "remove", "--force", &path_str]).map(|_| ())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Every fixture git invocation runs with empty global and system
    /// config: host settings (signing, aliases, `init.defaultBranch`, ...)
    /// must never leak into a test repo.
    fn git_cmd(dir: &Path, args: &[&str]) -> std::process::Output {
        Command::new("git")
            .arg("-C")
            .arg(dir)
            .args(args)
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_SYSTEM", "/dev/null")
            .output()
            .expect("git runs")
    }

    fn git(dir: &Path, args: &[&str]) {
        let output = git_cmd(dir, args);
        assert!(
            output.status.success(),
            "git {args:?} failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
    }

    fn init_repo() -> tempfile::TempDir {
        let dir = tempfile::tempdir().expect("tempdir");
        git(dir.path(), &["init", "-q", "-b", "main"]);
        git(dir.path(), &["config", "user.email", "test@example.com"]);
        git(dir.path(), &["config", "user.name", "Test"]);
        dir
    }

    fn commit(dir: &Path, file: &str, contents: &str, message: &str) -> String {
        std::fs::write(dir.join(file), contents).expect("write");
        git(dir, &["add", "-A"]);
        git(dir, &["commit", "-qm", message]);
        String::from_utf8_lossy(&git_cmd(dir, &["rev-parse", "HEAD"]).stdout)
            .trim()
            .to_owned()
    }

    #[test]
    fn repo_root_resolves_the_top_level() {
        let dir = init_repo();
        let nested = dir.path().join("crates").join("inner");
        std::fs::create_dir_all(&nested).expect("mkdir");

        // A subdirectory resolves to the top level — and canonicalized on
        // both sides, so a symlinked temp directory cannot skew it.
        assert_eq!(
            repo_root(&nested).expect("root"),
            dir.path().canonicalize().expect("canonical")
        );
    }

    #[test]
    fn repo_root_rejects_a_non_repository() {
        let dir = tempfile::tempdir().expect("tempdir");
        let err = repo_root(dir.path()).expect_err("not a repo");
        assert!(err.to_string().contains("not a git repository"), "{err}");
    }

    #[test]
    fn a_worktree_materializes_its_rev_and_goes_away() {
        let dir = init_repo();
        let repo = dir.path();
        commit(repo, "f.txt", "a\n", "base");
        git(repo, &["switch", "-qc", "feature"]);
        commit(repo, "g.txt", "feature\n", "feature");
        // `feature` stays checked out in the main workspace — `--detach`
        // must still materialize it.
        let tip = commit(repo, "h.txt", "feature again\n", "feature tip");

        let worktree = worktree_add_detached(repo, "feature").expect("worktree");

        // The rev's whole tree is on disk — every commit of the branch —
        // and the main workspace is untouched: still on `feature` at the
        // same tip.
        assert_eq!(
            std::fs::read_to_string(worktree.join("h.txt")).expect("read"),
            "feature again\n"
        );
        assert!(worktree.join("g.txt").try_exists().expect("exists"));
        assert_eq!(
            String::from_utf8_lossy(&git_cmd(repo, &["rev-parse", "HEAD"]).stdout)
                .trim()
                .to_owned(),
            tip
        );

        worktree_remove(repo, &worktree).expect("remove");
        assert!(!worktree.exists());
        // The administrative entry went with it: one worktree remains.
        let list = git_cmd(repo, &["worktree", "list"]);
        assert_eq!(String::from_utf8_lossy(&list.stdout).lines().count(), 1);
    }

    #[test]
    fn a_worktree_rejects_refs_starting_with_a_dash() {
        let dir = init_repo();
        let err = worktree_add_detached(dir.path(), "-feature").expect_err("dash");
        assert!(err.to_string().contains("must not start with"), "{err}");
    }
}
