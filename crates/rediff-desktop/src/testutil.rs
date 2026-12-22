//! Shared fixtures for the tests: throwaway git repositories, built with
//! the machine's own gitconfig kept out of the way — the fixtures must
//! behave the same on every machine the suite runs on.

use std::path::Path;
use std::process::Command;

/// A git invocation for test setup: identity env set, and the
/// machine's global/system gitconfig kept out (it can inject e.g.
/// `commit.gpgsign`), failure panics with git's stderr.
pub fn run_git(repo: &Path, args: &[&str]) {
    let out = Command::new("git")
        .arg("-C")
        .arg(repo)
        .args(args)
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_SYSTEM", "/dev/null")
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

/// Build a throwaway repository with a `feature` branch off `main`.
pub fn repo_with_branches() -> tempfile::TempDir {
    let dir = tempfile::tempdir().expect("tempdir");
    let repo = dir.path();
    run_git(repo, &["init", "--initial-branch=main", "."]);
    run_git(repo, &["commit", "--allow-empty", "-m", "initial"]);
    run_git(repo, &["branch", "feature"]);
    dir
}

/// Switch the main workspace's branch with raw git — fixtures may;
/// the app never does.
pub fn raw_checkout(repo: &Path, branch: &str) {
    run_git(repo, &["checkout", "-q", branch]);
}

/// The commit HEAD names.
pub fn head(repo: &Path) -> String {
    let out = Command::new("git")
        .arg("-C")
        .arg(repo)
        .args(["rev-parse", "HEAD"])
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_SYSTEM", "/dev/null")
        .output()
        .expect("git runs");
    assert!(out.status.success(), "git rev-parse HEAD failed");
    String::from_utf8(out.stdout)
        .expect("utf8")
        .trim()
        .to_owned()
}
