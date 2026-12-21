use std::path::Path;

use tokio::process::Command;

use crate::{RediffError, error::RediffResult};

pub async fn detached_checkout(repo: &Path, ref_: &str) -> RediffResult<()> {
    run_git(repo, &["checkout", "--detach", ref_]).await?;
    Ok(())
}

pub async fn get_diff(repo: &Path, from_ref: Option<&str>, to_ref: &str) -> RediffResult<String> {
    let mut args = vec![
        "diff",
        "--no-ext-diff",
        "--no-textconv",
        "--src-prefix=a/",
        "--dst-prefix=b/",
        "-M",
        "--find-renames",
        "--unified=1000000",
    ];
    match from_ref {
        // Diff the two commits directly; the checkout state is
        // irrelevant to a ref-vs-ref diff.
        Some(from_ref) => {
            args.push(from_ref);
            args.push(to_ref);
        }
        // No `from_ref`: staged changes only — the index against
        // `to_ref` (normally `HEAD`). Unstaged edits and untracked
        // files are invisible until `git add` puts them in the index;
        // that is the point, not a limitation to work around.
        None => {
            args.push("--cached");
            args.push(to_ref);
        }
    }
    let raw_diff = run_git(repo, &args).await?;
    Ok(String::from_utf8_lossy(&raw_diff).into_owned())
}

/// The text of `path` at `rev`, or `None` when it has none there
/// (a created file, or a ref that does not hold it). Used to query
/// the old side of a diff without disturbing the checkout.
pub async fn show_file(repo: &Path, rev: &str, path: &str) -> Option<String> {
    let bytes = run_git(repo, &["show", &format!("{rev}:{path}")])
        .await
        .ok()?;
    Some(String::from_utf8_lossy(&bytes).into_owned())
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
        String::from_utf8(
            git_cmd(dir)
                .args(["rev-parse", "HEAD"])
                .output()
                .unwrap()
                .stdout,
        )
        .unwrap()
        .trim()
        .to_string()
    }

    #[tokio::test]
    async fn get_diff_reports_changes_between_two_commits() {
        let dir = init_repo();
        let first = commit(dir.path(), &[("f.txt", "a\nb\n")], "first");
        let second = commit(dir.path(), &[("f.txt", "a\nCHANGED\n")], "second");

        let diff = get_diff(dir.path(), Some(&first), &second).await.unwrap();
        assert!(diff.contains("diff --git a/f.txt b/f.txt"), "{diff}");
        assert!(
            diff.contains("-b\n") && diff.contains("+CHANGED\n"),
            "{diff}"
        );
        // A ref-vs-ref diff is read-only: HEAD stays on the branch.
        let head = String::from_utf8(
            git_cmd(dir.path())
                .args(["rev-parse", "HEAD"])
                .output()
                .unwrap()
                .stdout,
        )
        .unwrap();
        assert_eq!(head.trim(), second);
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
            git_cmd(dir.path())
                .args(["rev-parse", "HEAD"])
                .output()
                .unwrap()
                .stdout,
        )
        .unwrap()
        .trim()
        .to_string();

        let diff = get_diff(dir.path(), Some(&first), &second).await.unwrap();
        assert!(diff.contains("rename from old.txt"), "{diff}");
        assert!(diff.contains("rename to new.txt"), "{diff}");
    }

    #[tokio::test]
    async fn get_diff_is_empty_for_identical_refs() {
        let dir = init_repo();
        let head = commit(dir.path(), &[("f.txt", "a\n")], "only");
        assert_eq!(get_diff(dir.path(), Some(&head), &head).await.unwrap(), "");
    }

    #[tokio::test]
    async fn get_diff_rejects_unknown_refs() {
        let dir = init_repo();
        let head = commit(dir.path(), &[("f.txt", "a\n")], "only");
        let err = get_diff(dir.path(), Some("no-such-ref"), &head)
            .await
            .unwrap_err();
        assert!(matches!(err, RediffError::Git(_)), "got {err}");
        assert!(err.to_string().contains("diff"), "{err}");
        let err = get_diff(dir.path(), Some(&head), "no-such-ref")
            .await
            .unwrap_err();
        assert!(matches!(err, RediffError::Git(_)), "got {err}");
        assert!(err.to_string().contains("diff"), "{err}");
    }

    #[tokio::test]
    async fn show_file_returns_the_blob_at_a_ref_or_none() {
        let dir = init_repo();
        let first = commit(
            dir.path(),
            &[("f.txt", "old\n"), ("gone.txt", "bye\n")],
            "first",
        );
        std::fs::remove_file(dir.path().join("gone.txt")).unwrap();
        let second = commit(dir.path(), &[("f.txt", "new\n")], "second");
        assert_eq!(
            show_file(dir.path(), &first, "f.txt").await.as_deref(),
            Some("old\n")
        );
        assert_eq!(
            show_file(dir.path(), &second, "f.txt").await.as_deref(),
            Some("new\n")
        );
        // Absent from the ref: a created file's old side, and a
        // deleted file at the new ref.
        assert_eq!(show_file(dir.path(), &second, "gone.txt").await, None);
        assert_eq!(show_file(dir.path(), &first, "created.txt").await, None);
    }

    #[tokio::test]
    async fn get_diff_rejects_a_non_repository() {
        let dir = tempfile::tempdir().unwrap();
        let err = get_diff(dir.path(), Some("HEAD"), "HEAD")
            .await
            .unwrap_err();
        assert!(matches!(err, RediffError::Git(_)), "got {err}");
    }

    #[tokio::test]
    async fn get_diff_without_from_ref_shows_staged_changes_only() {
        let dir = init_repo();
        let repo = dir.path();
        std::fs::write(repo.join("modified.txt"), "before\n").unwrap();
        std::fs::write(repo.join("deleted.txt"), "gone\n").unwrap();
        run_git(repo, &["add", "-A"]);
        run_git(repo, &["commit", "-qm", "base"]);

        // Unstaged edit, unstaged deletion, untracked file: none of
        // these is in the index, so none of them may appear.
        std::fs::write(repo.join("modified.txt"), "after\n").unwrap();
        std::fs::remove_file(repo.join("deleted.txt")).unwrap();
        std::fs::write(repo.join("untracked.txt"), "fresh\n").unwrap();
        assert_eq!(get_diff(repo, None, "HEAD").await.unwrap(), "");

        // Stage the edit, the deletion, and the new file: all three
        // are now index-vs-HEAD changes.
        run_git(repo, &["add", "modified.txt"]);
        run_git(repo, &["rm", "-q", "deleted.txt"]);
        run_git(repo, &["add", "untracked.txt"]);

        let diff = get_diff(repo, None, "HEAD").await.unwrap();
        assert!(
            diff.contains("diff --git a/modified.txt b/modified.txt"),
            "{diff}"
        );
        assert!(diff.contains("+after"), "{diff}");
        assert!(
            diff.contains("diff --git a/deleted.txt b/deleted.txt"),
            "{diff}"
        );
        assert!(
            diff.contains("diff --git a/untracked.txt b/untracked.txt"),
            "{diff}"
        );
        assert!(diff.contains("+fresh"), "{diff}");
        // Read-only: HEAD still names the `main` tip.
        let head = String::from_utf8(
            git_cmd(repo)
                .args(["rev-parse", "HEAD"])
                .output()
                .unwrap()
                .stdout,
        )
        .unwrap();
        let main = String::from_utf8(
            git_cmd(repo)
                .args(["rev-parse", "main"])
                .output()
                .unwrap()
                .stdout,
        )
        .unwrap();
        assert_eq!(head.trim(), main.trim());
    }

    #[tokio::test]
    async fn get_diff_without_from_ref_is_empty_for_a_clean_tree() {
        let dir = init_repo();
        let _ = commit(dir.path(), &[("f.txt", "a\n")], "only");
        assert_eq!(get_diff(dir.path(), None, "HEAD").await.unwrap(), "");
    }
}
