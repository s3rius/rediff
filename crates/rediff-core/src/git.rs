use std::path::Path;

use tokio::process::Command;

use crate::{RediffError, error::RediffResult};

pub async fn get_diff<'a>(repo: &Path, from_ref: &str, to_ref: &str) -> RediffResult<String> {
    run_git(repo, &["checkout", "--detach", from_ref]).await?;
    // Diff the two commits directly. A bare `git diff <to_ref>` would
    // compare the checked-out working tree (the `from_ref` state)
    // *against* `to_ref`, i.e. produce the diff backwards.
    let raw_diff = run_git(
        repo,
        &[
            "diff",
            "--no-ext-diff",
            "--no-textconv",
            "--src-prefix=a/",
            "--dst-prefix=b/",
            "-M",
            "--find-renames",
            "--unified=1000000",
            from_ref,
            to_ref,
        ],
    )
    .await?;
    Ok(String::from_utf8_lossy(&raw_diff).to_string())
}

async fn run_git(repo: &Path, args: &[&str]) -> RediffResult<Vec<u8>> {
    let output = Command::new("git")
        .arg("-C")
        .arg(repo)
        .args(args)
        .output()
        .await
        .map_err(|err| RediffError::Git(format!("failed to spawn git: {err}")))?;

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(RediffError::Git(format!(
            "`git {}` failed: {}",
            args.join(" "),
            stderr.trim()
        )));
    }

    Ok(output.stdout)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Every test git invocation runs with empty global and system
    /// config: host settings (signing, aliases, `init.defaultBranch`,
    /// `core.fileMode`, ...) must never leak into a test repo.
    fn git_cmd(dir: &Path) -> std::process::Command {
        let mut cmd = std::process::Command::new("git");
        cmd.arg("-C").arg(dir);
        cmd.env("GIT_CONFIG_GLOBAL", "/dev/null");
        cmd.env("GIT_CONFIG_SYSTEM", "/dev/null");
        cmd
    }

    fn run_git(dir: &Path, args: &[&str]) {
        let output = git_cmd(dir).args(args).output().unwrap();
        assert!(
            output.status.success(),
            "git {args:?} failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
    }

    fn init_repo() -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        run_git(dir.path(), &["init", "-q", "-b", "main"]);
        run_git(dir.path(), &["config", "user.email", "test@example.com"]);
        run_git(dir.path(), &["config", "user.name", "Test"]);
        dir
    }

    fn commit(dir: &Path, files: &[(&str, &str)], message: &str) -> String {
        for (name, contents) in files {
            std::fs::write(dir.join(name), contents).unwrap();
        }
        run_git(dir, &["add", "-A"]);
        run_git(dir, &["commit", "-qm", message]);
        String::from_utf8(git_cmd(dir).args(["rev-parse", "HEAD"]).output().unwrap().stdout)
        .unwrap()
        .trim()
        .to_string()
    }

    #[tokio::test]
    async fn get_diff_reports_changes_between_two_commits() {
        let dir = init_repo();
        let first = commit(dir.path(), &[("f.txt", "a\nb\n")], "first");
        let second = commit(dir.path(), &[("f.txt", "a\nCHANGED\n")], "second");

        let diff = get_diff(dir.path(), &first, &second).await.unwrap();
        assert!(diff.contains("diff --git a/f.txt b/f.txt"), "{diff}");
        assert!(diff.contains("-b\n") && diff.contains("+CHANGED\n"), "{diff}");
        // The checkout side effect is part of the contract: HEAD is
        // left detached at `from_ref`.
        let head = String::from_utf8(
            git_cmd(dir.path()).args(["rev-parse", "HEAD"]).output().unwrap().stdout,
        )
        .unwrap();
        assert_eq!(head.trim(), first);
    }

    #[tokio::test]
    async fn get_diff_detects_renames() {
        let dir = init_repo();
        let first = commit(dir.path(), &[("old.txt", "keep\n-old\n")], "first");
        std::fs::rename(dir.path().join("old.txt"), dir.path().join("new.txt")).unwrap();
        std::fs::write(dir.path().join("new.txt"), "keep\n+new\n").unwrap();
        run_git(dir.path(), &["add", "-A"]);
        run_git(dir.path(), &["commit", "-qm", "rename"]);
        let second = String::from_utf8(
            git_cmd(dir.path()).args(["rev-parse", "HEAD"]).output().unwrap().stdout,
        )
        .unwrap()
        .trim()
        .to_string();

        let diff = get_diff(dir.path(), &first, &second).await.unwrap();
        assert!(diff.contains("rename from old.txt"), "{diff}");
        assert!(diff.contains("rename to new.txt"), "{diff}");
    }

    #[tokio::test]
    async fn get_diff_is_empty_for_identical_refs() {
        let dir = init_repo();
        let head = commit(dir.path(), &[("f.txt", "a\n")], "only");
        assert_eq!(get_diff(dir.path(), &head, &head).await.unwrap(), "");
    }

    #[tokio::test]
    async fn get_diff_rejects_unknown_refs() {
        let dir = init_repo();
        let head = commit(dir.path(), &[("f.txt", "a\n")], "only");
        let err = get_diff(dir.path(), "no-such-ref", &head).await.unwrap_err();
        assert!(matches!(err, RediffError::Git(_)), "got {err}");
        assert!(err.to_string().contains("checkout"), "{err}");
        let err = get_diff(dir.path(), &head, "no-such-ref").await.unwrap_err();
        assert!(matches!(err, RediffError::Git(_)), "got {err}");
        assert!(err.to_string().contains("diff"), "{err}");
    }

    #[tokio::test]
    async fn get_diff_rejects_a_non_repository() {
        let dir = tempfile::tempdir().unwrap();
        let err = get_diff(dir.path(), "HEAD", "HEAD").await.unwrap_err();
        assert!(matches!(err, RediffError::Git(_)), "got {err}");
    }
}
