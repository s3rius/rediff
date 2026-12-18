//! Git operations the app owns (§5.3) — all via shelling out to the `git`
//! binary, no git crate. These run on the review worker thread, never on
//! the UI thread.
//!
//! The worktree helpers are the only writes: a branch review materializes
//! its branch in a detached worktree under the temp directory — the user's
//! workspace and branches are never touched — and the worktree goes away
//! with the session.

use std::process::Command;
use std::time::{SystemTime, UNIX_EPOCH};

/// A git failure with everything the user can act on: what was attempted
/// and git's own stderr.
#[derive(Debug, Clone)]
pub struct GitError {
    pub message: String,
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
fn git(repo: &std::path::Path, args: &[&str]) -> Result<String, GitError> {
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

/// Run git, tolerating a non-zero exit (the probe pattern: existence
/// checks). `None` means git itself failed to run or errored loudly.
fn git_quiet(repo: &std::path::Path, args: &[&str]) -> Option<String> {
    let output = Command::new("git")
        .arg("-C")
        .arg(repo)
        .args(args)
        .output()
        .ok()?;
    if output.status.success() {
        Some(String::from_utf8_lossy(&output.stdout).trim().to_owned())
    } else {
        None
    }
}

/// Local branches only (§3 #12): short names from `for-each-ref`, sorted
/// alphabetically.
pub fn list_branches(repo: &std::path::Path) -> Result<Vec<String>, GitError> {
    let stdout = git(
        repo,
        &["for-each-ref", "--format=%(refname:short)", "refs/heads"],
    )?;
    let mut branches: Vec<String> = stdout
        .lines()
        .map(str::trim)
        .filter(|name| !name.is_empty())
        .map(str::to_owned)
        .collect();
    branches.sort();
    branches.dedup();
    Ok(branches)
}

/// The checked-out branch (`symbolic-ref --short HEAD`). A detached HEAD
/// or an unreadable ref is simply `None` — no marker.
pub fn current_branch(repo: &std::path::Path) -> Option<String> {
    git_quiet(repo, &["symbolic-ref", "--short", "HEAD"]).filter(|name| !name.is_empty())
}

/// The prefix every rediff worktree directory carries — the prune keys on
/// it to tell a session's leftovers apart from anything else.
const WORKTREE_PREFIX: &str = "rediff-";

/// Materialize `branch` in a fresh detached worktree under the system temp
/// directory: `git worktree add --detach <temp>/rediff-<pid>-<nanos>
/// <branch>`.
///
/// Detached means no branch is created — `refs/heads` is untouched — and
/// git's "already checked out" guard cannot fire: a branch sitting in the
/// main workspace (or another worktree) still gets its commit materialized
/// here. What lands on disk is the branch's tip and nothing else: the main
/// workspace's untracked and ignored files stay behind, no hand-rolled
/// filter needed.
///
/// The caller owns removal ([`worktree_remove`]); a session that ends
/// badly leaves it to the prune at the next project open
/// ([`prune_temp_worktrees`]).
pub fn worktree_add_detached(
    repo: &std::path::Path,
    branch: &str,
) -> Result<std::path::PathBuf, GitError> {
    // The name carries the pid and the current nanoseconds: unique across
    // processes and sessions alike. The exists-check plus retry covers
    // the vanishingly rare collision.
    for _ in 0..8 {
        let path = candidate_worktree_path();
        if path.exists() {
            continue;
        }
        let path_str = path.to_string_lossy().into_owned();
        match git(
            repo,
            &["worktree", "add", "--detach", path_str.as_str(), branch],
        ) {
            Ok(_) => return Ok(path),
            // Lost the race for the name: the next round takes a fresh candidate.
            Err(err) if err.message.contains("already exists") => {}
            Err(err) => return Err(err),
        }
    }
    Err(GitError::new(
        "could not find a free temporary worktree path",
    ))
}

/// The next candidate worktree path: the system temp directory, prefixed
/// and stamped with the pid and the current nanoseconds.
fn candidate_worktree_path() -> std::path::PathBuf {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or_default(|since| since.as_nanos());
    std::env::temp_dir().join(format!("{WORKTREE_PREFIX}{}-{nanos:x}", std::process::id()))
}

/// Remove a [`worktree_add_detached`] worktree: its directory and its
/// administrative entry. `--force` because the session may have left
/// writes inside (LSP caches and the like) — rediff owns the directory
/// outright.
pub fn worktree_remove(repo: &std::path::Path, path: &std::path::Path) -> Result<(), GitError> {
    let path_str = path.to_string_lossy().into_owned();
    git(repo, &["worktree", "remove", "--force", path_str.as_str()]).map(|_| ())
}

/// The worktree paths registered for `repo`, main workspace first — the
/// `git worktree list --porcelain` output, one path per `worktree` line.
pub fn worktree_list(repo: &std::path::Path) -> Result<Vec<std::path::PathBuf>, GitError> {
    let stdout = git(repo, &["worktree", "list", "--porcelain"])?;
    Ok(stdout
        .lines()
        .filter_map(|line| line.strip_prefix("worktree "))
        .map(std::path::PathBuf::from)
        .collect())
}

/// Remove every stale rediff worktree of `repo` — leftovers of sessions
/// that ended badly (a crash, a killed process) — then `git worktree
/// prune` drops administrative entries whose directories are already gone.
///
/// At project-open time no review session is live, so every worktree
/// directory under the temp dir carrying the rediff prefix belongs to a
/// dead session. A worktree that is not ours is never touched.
pub fn prune_temp_worktrees(repo: &std::path::Path) -> Result<(), GitError> {
    let temp = std::env::temp_dir();
    let stale = worktree_list(repo)?
        .into_iter()
        .filter(|path| {
            path.starts_with(&temp)
                && path
                    .file_name()
                    .and_then(|name| name.to_str())
                    .is_some_and(|name| name.starts_with(WORKTREE_PREFIX))
        })
        .collect::<Vec<_>>();
    for path in &stale {
        // The directory may already be gone: the remove then fails, and
        // the prune below drops the administrative entry instead.
        if let Err(err) = worktree_remove(repo, path) {
            tracing::debug!(
                "stale worktree `{}` could not be removed: {err}",
                path.display()
            );
        }
    }
    git(repo, &["worktree", "prune"]).map(|_| ())
}

/// The default branch `D` (§3 #9): the first existing of `main, master,
/// dev, develop, trunk, default` — local branch first, then
/// `origin/<name>`. Nothing of the six resolves: fall back to
/// `git var GIT_DEFAULT_BRANCH`, whose answer must itself resolve to an
/// existing local or `origin/` ref. Nothing at all: an error.
pub fn default_branch_ref(repo: &std::path::Path) -> Result<String, GitError> {
    const CANDIDATES: [&str; 6] = ["main", "master", "dev", "develop", "trunk", "default"];
    for name in CANDIDATES {
        if let Some(found) = resolve_ref(repo, name) {
            return Ok(found);
        }
    }
    let name = git(repo, &["var", "GIT_DEFAULT_BRANCH"]).map_err(|err| {
        GitError::new(format!(
            "cannot determine the default branch: {}",
            err.message
        ))
    })?;
    if name.is_empty() {
        return Err(GitError::new(
            "the repository has no resolvable default branch",
        ));
    }
    resolve_ref(repo, &name).ok_or_else(|| {
        GitError::new(format!(
            "git reports the default branch as `{name}`, but it does not exist"
        ))
    })
}

/// A branch name as a ref that exists: local first, then `origin/`.
fn resolve_ref(repo: &std::path::Path, name: &str) -> Option<String> {
    [
        format!("refs/heads/{name}"),
        format!("refs/remotes/origin/{name}"),
    ]
    .into_iter()
    .find(|candidate| git_quiet(repo, &["rev-parse", "--verify", "--quiet", candidate]).is_some())
}

/// The closest branching point (§3 #8): `git merge-base <X> <D-ref>` →
/// SHA. Two failures per §5.4 #5: unrelated histories (git exits 1) and
/// X == D — git does *not* fail there (a commit is its own merge-base),
/// so the two sides are normalized to full ref names and compared first.
/// (Name comparison, not SHA: two branches sitting on one commit still
/// have a legitimate — if empty — diff.)
pub fn merge_base(
    repo: &std::path::Path,
    branch: &str,
    default_ref: &str,
) -> Result<String, GitError> {
    let x_ref = git(repo, &["rev-parse", "--symbolic-full-name", branch])?;
    let d_ref = git(repo, &["rev-parse", "--symbolic-full-name", default_ref])?;
    if x_ref == d_ref {
        return Err(GitError::new(format!(
            "`{branch}` is the default branch — there is no diff against itself"
        )));
    }
    let sha = git(repo, &["merge-base", branch, default_ref])?;
    if sha.is_empty() {
        return Err(GitError::new(format!(
            "git merge-base found no branching point between `{branch}` and `{default_ref}`"
        )));
    }
    Ok(sha)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A git invocation for test setup: identity env set (the machine's
    /// gitconfig can inject e.g. `commit.gpgsign`), failure panics with
    /// git's stderr.
    fn run_git(repo: &std::path::Path, args: &[&str]) {
        let out = Command::new("git")
            .arg("-C")
            .arg(repo)
            .args(args)
            .env("GIT_AUTHOR_NAME", "rediff")
            .env("GIT_AUTHOR_EMAIL", "rediff@example.com")
            .env("GIT_COMMITTER_NAME", "rediff")
            .env("GIT_COMMITTER_EMAIL", "rediff@example.com")
            .output()
            .expect("git runs");
        assert!(
            out.status.success(),
            "git {args:?} failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
    }

    /// Build a throwaway repository with a couple of branches.
    fn repo_with_branches() -> tempfile::TempDir {
        let dir = tempfile::tempdir().expect("tempdir");
        let repo = dir.path();
        run_git(repo, &["init", "--initial-branch=main", "."]);
        run_git(repo, &["commit", "--allow-empty", "-m", "initial"]);
        run_git(repo, &["branch", "feature"]);
        dir
    }

    /// Switch the main workspace's branch with raw git — the app itself
    /// never checks out anymore, but a fixture may.
    fn raw_checkout(repo: &std::path::Path, branch: &str) {
        run_git(repo, &["checkout", "-q", branch]);
    }

    #[test]
    fn branches_are_listed_locally_and_sorted() {
        let dir = repo_with_branches();
        let branches = list_branches(dir.path()).expect("list");
        assert_eq!(branches, vec!["feature".to_owned(), "main".to_owned()]);
    }

    #[test]
    fn current_branch_marks_the_checkout() {
        let dir = repo_with_branches();
        assert_eq!(current_branch(dir.path()).as_deref(), Some("main"));
        raw_checkout(dir.path(), "feature");
        assert_eq!(current_branch(dir.path()).as_deref(), Some("feature"));
    }

    #[test]
    fn default_branch_prefers_local_over_origin() {
        let dir = repo_with_branches();
        // `main` exists locally and as no remote: the local ref wins.
        assert_eq!(
            default_branch_ref(dir.path()).expect("default"),
            "refs/heads/main"
        );
    }

    #[test]
    fn merge_base_finds_the_branching_point() {
        let dir = repo_with_branches();
        let default = default_branch_ref(dir.path()).expect("default");
        let sha = merge_base(dir.path(), "feature", &default).expect("merge-base");
        assert_eq!(sha.len(), 40, "a sha1: {sha}");
    }

    #[test]
    fn merge_base_of_the_same_branch_fails() {
        let dir = repo_with_branches();
        let default = default_branch_ref(dir.path()).expect("default");
        assert!(merge_base(dir.path(), "main", &default).is_err());
    }

    #[test]
    fn the_worktree_carries_the_branch_tip_and_nothing_else() {
        let dir = repo_with_branches();
        let repo = dir.path();

        // `feature` grows a file of its own; the main workspace picks up
        // loose ends that must NOT ride along.
        raw_checkout(repo, "feature");
        std::fs::write(repo.join("feature-only.txt"), "mine\n").expect("write");
        run_git(repo, &["add", "-A"]);
        run_git(repo, &["commit", "-qm", "feature work"]);
        raw_checkout(repo, "main");
        std::fs::write(repo.join("untracked.txt"), "loose\n").expect("write");
        std::fs::write(repo.join(".gitignore"), "ignored.txt\n").expect("write");
        std::fs::write(repo.join("ignored.txt"), "hidden\n").expect("write");

        let wt = worktree_add_detached(repo, "feature").expect("add");
        assert!(wt.is_dir());
        assert_eq!(
            std::fs::read_to_string(wt.join("feature-only.txt")).expect("read"),
            "mine\n",
            "the worktree carries the branch's tip"
        );
        // A fresh checkout materializes tracked files only: the main
        // workspace's untracked and ignored files stay behind.
        assert!(!wt.join("untracked.txt").exists());
        assert!(!wt.join("ignored.txt").exists());
        // No branch was created — `refs/heads` is untouched.
        assert_eq!(
            list_branches(repo).expect("list"),
            vec!["feature".to_owned(), "main".to_owned()]
        );

        worktree_remove(repo, &wt).expect("remove");
        assert!(!wt.exists());
        assert_eq!(worktree_list(repo).expect("list").len(), 1);
    }

    #[test]
    fn detach_works_when_the_branch_is_the_current_checkout() {
        let dir = repo_with_branches();
        let repo = dir.path();
        // `feature` is checked out in the main workspace right now: a
        // plain `git worktree add <path> feature` would be refused
        // ("already checked out"); detached is not.
        raw_checkout(repo, "feature");
        let wt = worktree_add_detached(repo, "feature").expect("add");
        assert!(wt.is_dir());
        worktree_remove(repo, &wt).expect("remove");
        assert!(!wt.exists());
    }

    #[test]
    fn prune_removes_stale_rediff_worktrees_and_leaves_others_alone() {
        let dir = repo_with_branches();
        let repo = dir.path();

        // A session that ended badly with its directory still on disk…
        let abandoned = worktree_add_detached(repo, "feature").expect("add");
        // …and one whose directory is already gone: only the administrative
        // entry remains.
        let vanished = worktree_add_detached(repo, "feature").expect("add");
        std::fs::remove_dir_all(&vanished).expect("remove dir");

        // A worktree that is not ours — under the temp dir, wrong prefix.
        let foreign_dir = tempfile::tempdir().expect("tempdir");
        let foreign = foreign_dir.path().join("not-rediff");
        run_git(
            repo,
            &[
                "worktree",
                "add",
                "--detach",
                foreign.to_str().expect("utf8 path"),
                "feature",
            ],
        );

        prune_temp_worktrees(repo).expect("prune");

        let remaining = worktree_list(repo).expect("list");
        assert_eq!(remaining.len(), 2, "main + the foreign one: {remaining:?}");
        assert!(!abandoned.exists());
        assert!(foreign.is_dir());
    }

    #[test]
    fn prune_is_a_no_op_without_temp_worktrees() {
        let dir = repo_with_branches();
        prune_temp_worktrees(dir.path()).expect("prune");
        assert_eq!(worktree_list(dir.path()).expect("list").len(), 1);
    }
}
