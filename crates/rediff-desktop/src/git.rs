//! Git operations the app owns (§5.3) — all via shelling out to the `git`
//! binary, no git crate. These run on the review worker thread, never on
//! the UI thread.

use std::process::Command;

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
    let stdout = git(repo, &["for-each-ref", "--format=%(refname:short)", "refs/heads"])?;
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
    git_quiet(repo, &["symbolic-ref", "--short", "HEAD"])
        .filter(|name| !name.is_empty())
}

/// `git checkout <branch>`. A dirty tree that conflicts fails here with
/// git's stderr — no stash, no auto-commit magic (§3 #22).
pub fn checkout(repo: &std::path::Path, branch: &str) -> Result<(), GitError> {
    git(repo, &["checkout", branch]).map(|_| ())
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
    let name = git(repo, &["var", "GIT_DEFAULT_BRANCH"])
        .map_err(|err| GitError::new(format!("cannot determine the default branch: {}", err.message)))?;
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
    .find(|candidate| {
        git_quiet(repo, &["rev-parse", "--verify", "--quiet", candidate]).is_some()
    })
}

/// The closest branching point (§3 #8): `git merge-base <X> <D-ref>` →
/// SHA. Two failures per §5.4 #5: unrelated histories (git exits 1) and
/// X == D — git does *not* fail there (a commit is its own merge-base),
/// so the two sides are normalized to full ref names and compared first.
/// (Name comparison, not SHA: two branches sitting on one commit still
/// have a legitimate — if empty — diff.)
pub fn merge_base(repo: &std::path::Path, branch: &str, default_ref: &str) -> Result<String, GitError> {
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

    /// Build a throwaway repository with a couple of branches.
    fn repo_with_branches() -> tempfile::TempDir {
        let dir = tempfile::tempdir().expect("tempdir");
        let repo = dir.path();
        let run = |args: &[&str]| {
            // Capture stderr so a failure names its real cause (the global
            // gitconfig can inject e.g. `commit.gpgsign`).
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
        };
        run(&["init", "--initial-branch=main", "."]);
        run(&["commit", "--allow-empty", "-m", "initial"]);
        run(&["branch", "feature"]);
        dir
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
        checkout(dir.path(), "feature").expect("checkout");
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
    fn checkout_of_a_missing_branch_reports_git() {
        let dir = repo_with_branches();
        let err = checkout(dir.path(), "nosuchbranch").expect_err("must fail");
        assert!(
            !err.message.is_empty(),
            "the failure carries git's explanation"
        );
    }
}