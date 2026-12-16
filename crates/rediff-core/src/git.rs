//! Read-only git access (PLAN.md §4): diff fetching and untracked-file
//! synthesis.
//!
//! Everything here reads only — the tool never modifies repository state (§2).

use std::path::{Path, PathBuf};

use tokio::process::Command;

use crate::error::RediffError;
use crate::model::DiffSource;

/// Fetch the raw diff for `source` against the working tree: `git diff <ref>`
/// (§4) plus synthesized whole-file additions for untracked files.
///
/// The result is raw git-diff text — exported for the frontend's cache
/// key (the split result is cached under a digest of it); parsing happens
/// inside [`split_diffs`](crate::split_diffs).
/// The invocation is hardened against the user's gitconfig — same spirit as
/// the plan's explicit `-M --find-renames` (rename detection must not depend
/// on gitconfig):
///
/// * `--no-ext-diff` — an external diff tool (`diff.external`, e.g. difft)
///   would replace the unified diff entirely.
/// * `--src-prefix=a/ --dst-prefix=b/` — `diff.mnemonicprefix` /
///   `diff.noprefix` would rewrite the `a/`/`b/` prefixes that the
///   synthesized additions and the future parser rely on.
pub async fn fetch_diff(repo: &Path, source: &DiffSource) -> Result<String, RediffError> {
    let DiffSource::Ref(reference) = source;

    let stdout = run_git(
        repo,
        &[
            "diff",
            "--no-ext-diff",
            "--src-prefix=a/",
            "--dst-prefix=b/",
            "-M",
            "--find-renames",
            reference.as_str(),
        ],
    )
    .await?;
    // Git escapes non-ASCII paths in patch output (`core.quotePath`), but file
    // *content* bytes can still be invalid UTF-8. Lossy-convert instead of
    // failing the whole run: the affected hunk visibly carries replacement
    // characters rather than silently corrupting anything.
    let mut diff = String::from_utf8_lossy(&stdout).into_owned();

    for path in untracked_files(repo).await? {
        let addition = synthesize_addition(repo, &path).await?;
        if !diff.is_empty() && !diff.ends_with('\n') {
            diff.push('\n');
        }
        diff.push_str(&addition);
    }

    Ok(diff)
}

/// Run `git -C <repo> <args>` and return its raw stdout.
async fn run_git(repo: &Path, args: &[&str]) -> Result<Vec<u8>, RediffError> {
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

/// Untracked files, repo-relative, respecting ignore rules
/// (`--exclude-standard`). `-z` keeps paths raw: NUL-separated, no C-escaping.
async fn untracked_files(repo: &Path) -> Result<Vec<PathBuf>, RediffError> {
    let stdout = run_git(repo, &["ls-files", "--others", "--exclude-standard", "-z"]).await?;

    stdout
        .split(|byte| *byte == 0)
        .filter(|entry| !entry.is_empty())
        .map(|entry| {
            std::str::from_utf8(entry).map(PathBuf::from).map_err(|_| {
                RediffError::Git(format!(
                    "untracked file name is not valid UTF-8: {}",
                    String::from_utf8_lossy(entry)
                ))
            })
        })
        .collect()
}

/// Build the git-diff entry git itself would show for a brand-new file: a
/// whole-file addition from `/dev/null` (§4). The shapes match git's
/// canonical output (verified against git 2.56) — except for the
/// `index <old>..<new>` line, which is informational; computing blob IDs
/// would mean hashing every untracked file for zero functional value.
async fn synthesize_addition(repo: &Path, path: &Path) -> Result<String, RediffError> {
    let full_path = repo.join(path);
    let content = tokio::fs::read(&full_path).await.map_err(|err| {
        RediffError::Git(format!("cannot read untracked file `{}`: {err}", path.display()))
    })?;
    let mode = file_mode(&full_path).await?;
    let path_display = path.display();
    let header = format!(
        "diff --git a/{path_display} b/{path_display}\nnew file mode {mode}\n"
    );

    let Ok(text) = std::str::from_utf8(&content) else {
        // Invalid UTF-8 cannot flow through the `String`-bound pipeline
        // (§5); it gets the marker form git uses for binary files.
        return Ok(format!("{header}Binary files /dev/null and b/{path_display} differ\n"));
    };
    if content.contains(&0) {
        // NUL byte: git's binary heuristic.
        return Ok(format!("{header}Binary files /dev/null and b/{path_display} differ\n"));
    }
    if text.is_empty() {
        // Empty file: git shows the header lines only — no `---`/`+++`, no
        // hunk (verified against git 2.56).
        return Ok(header);
    }

    let lines = line_count(text);
    // Git omits the line count when it is exactly 1 (`@@ -0,0 +1 @@`).
    let range = if lines == 1 {
        "+1".to_owned()
    } else {
        format!("+1,{lines}")
    };

    let mut diff = format!(
        "{header}--- /dev/null\n+++ b/{path_display}\n@@ -0,0 {range} @@\n"
    );
    for line in text.split_inclusive('\n') {
        diff.push('+');
        diff.push_str(line);
        if !line.ends_with('\n') {
            // Git puts the marker on its own line, after the content line's
            // newline: `+tail\n\ No newline at end of file\n`.
            diff.push('\n');
            diff.push_str("\\ No newline at end of file\n");
        }
    }
    Ok(diff)
}

/// Number of lines in `text`: newline count, plus one for a trailing line
/// without a newline (git counts that as a line too).
fn line_count(text: &str) -> usize {
    if text.is_empty() {
        0
    } else {
        text.matches('\n').count() + usize::from(!text.ends_with('\n'))
    }
}

/// The `new file mode` value: git reports executables as `100755`, everything
/// else as `100644`.
async fn file_mode(path: &Path) -> Result<&'static str, RediffError> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;

        let metadata = tokio::fs::metadata(path).await.map_err(|err| {
            RediffError::Git(format!("cannot stat untracked file `{}`: {err}", path.display()))
        })?;
        Ok(if metadata.permissions().mode() & 0o111 != 0 {
            "100755"
        } else {
            "100644"
        })
    }
    #[cfg(not(unix))]
    {
        // No Unix permission bits to inspect; git would report 100644 too.
        Ok("100644")
    }
}

#[cfg(test)]
mod tests {
    use std::path::Path;
    use std::process::Command as StdCommand;

    use tempfile::TempDir;

    use super::*;

    /// Isolated `git` invocation for test setup: no user/system config leaks
    /// in (the test machine may have `diff.external`, GPG signing, etc.
    /// configured globally).
    fn git(dir: &Path, args: &[&str]) {
        let status = StdCommand::new("git")
            .arg("-C")
            .arg(dir)
            .arg("-c")
            .arg("commit.gpgsign=false")
            .args(args)
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_SYSTEM", "/dev/null")
            .status()
            .expect("git is installed");
        assert!(status.success(), "`git {args:?}` failed in {}", dir.display());
    }

    fn write(dir: &Path, name: &str, content: &str) {
        std::fs::write(dir.join(name), content).expect("write test file");
    }

    fn init_repo() -> TempDir {
        let dir = tempfile::tempdir().expect("temp dir");
        git(dir.path(), &["init", "-q"]);
        git(dir.path(), &["config", "user.email", "test@example.com"]);
        git(dir.path(), &["config", "user.name", "Test"]);
        dir
    }

    #[tokio::test]
    async fn fetch_diff_combines_tracked_changes_with_untracked_additions() {
        let dir = init_repo();
        let repo = dir.path();

        write(repo, "kept.txt", "kept\n");
        write(repo, "modified.txt", "before\n");
        write(repo, "deleted.txt", "gone\n");
        git(repo, &["add", "-A"]);
        git(repo, &["commit", "-qm", "base"]);

        // Worktree vs HEAD: modify, delete, add untracked files.
        write(repo, "modified.txt", "after\n");
        std::fs::remove_file(repo.join("deleted.txt")).expect("remove file");
        write(repo, "new.txt", "fresh\nlines\n");
        write(repo, "ignored.txt", "hidden\n");
        write(repo, ".gitignore", "ig*\n");

        let diff = fetch_diff(repo, &DiffSource::Ref("HEAD".to_owned()))
            .await
            .expect("fetch succeeds");

        // Tracked modification + deletion.
        assert!(
            diff.contains("diff --git a/modified.txt b/modified.txt"),
            "{diff}"
        );
        assert!(diff.contains("+after"), "{diff}");
        assert!(
            diff.contains("diff --git a/deleted.txt b/deleted.txt"),
            "{diff}"
        );
        assert!(diff.contains("-gone"), "{diff}");
        // Untracked: synthesized whole-file additions.
        assert!(diff.contains("diff --git a/new.txt b/new.txt"), "{diff}");
        assert!(diff.contains("+fresh\n+lines"), "{diff}");
        // The .gitignore file itself is untracked, so it is synthesized too…
        assert!(
            diff.contains("diff --git a/.gitignore b/.gitignore"),
            "{diff}"
        );
        // …while --exclude-standard keeps ignored.txt out.
        assert!(!diff.contains("ignored.txt"), "{diff}");
    }

    #[tokio::test]
    async fn synthesize_addition_matches_git_output_shapes() {
        // Synthesis only reads/stats files — no repo needed.
        let dir = tempfile::tempdir().expect("temp dir");
        let repo = dir.path();

        write(repo, "empty.txt", "");
        write(repo, "one.txt", "one\n");
        write(repo, "many.txt", "a\nb\nc\n");
        write(repo, "no-nl.txt", "tail");
        write(repo, "binary.dat", "x\0y");
        std::fs::write(repo.join("invalid-utf8.bin"), [0xff, 0xfe]).expect("write bytes");

        // Empty file: header lines only — no `---`/`+++`, no hunk.
        assert_eq!(
            synthesize_addition(repo, Path::new("empty.txt")).await.expect("synth"),
            "diff --git a/empty.txt b/empty.txt\nnew file mode 100644\n"
        );
        // Single line: git omits the `,1` count.
        assert_eq!(
            synthesize_addition(repo, Path::new("one.txt")).await.expect("synth"),
            "diff --git a/one.txt b/one.txt\nnew file mode 100644\n\
             --- /dev/null\n\
             +++ b/one.txt\n\
             @@ -0,0 +1 @@\n\
             +one\n"
        );
        assert_eq!(
            synthesize_addition(repo, Path::new("many.txt")).await.expect("synth"),
            "diff --git a/many.txt b/many.txt\nnew file mode 100644\n\
             --- /dev/null\n\
             +++ b/many.txt\n\
             @@ -0,0 +1,3 @@\n\
             +a\n\
             +b\n\
             +c\n"
        );
        // Missing trailing newline: marker after the last `+` line.
        assert_eq!(
            synthesize_addition(repo, Path::new("no-nl.txt")).await.expect("synth"),
            "diff --git a/no-nl.txt b/no-nl.txt\nnew file mode 100644\n\
             --- /dev/null\n\
             +++ b/no-nl.txt\n\
             @@ -0,0 +1 @@\n\
             +tail\n\
             \\ No newline at end of file\n"
        );
        // NUL byte and invalid UTF-8 both get git's binary marker form.
        for name in ["binary.dat", "invalid-utf8.bin"] {
            assert_eq!(
                synthesize_addition(repo, Path::new(name)).await.expect("synth"),
                format!(
                    "diff --git a/{name} b/{name}\n\
                     new file mode 100644\n\
                     Binary files /dev/null and b/{name} differ\n"
                )
            );
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn synthesize_addition_reports_executable_mode() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().expect("temp dir");
        let repo = dir.path();
        write(repo, "script.sh", "#!/bin/sh\n");
        std::fs::set_permissions(repo.join("script.sh"), std::fs::Permissions::from_mode(0o755))
            .expect("chmod");

        let diff = synthesize_addition(repo, Path::new("script.sh"))
            .await
            .expect("synth");
        assert!(
            diff.starts_with("diff --git a/script.sh b/script.sh\nnew file mode 100755\n"),
            "{diff}"
        );
    }

    #[tokio::test]
    async fn fetch_diff_fails_on_bad_ref() {
        let dir = init_repo();
        let repo = dir.path();
        write(repo, "f.txt", "x\n");
        git(repo, &["add", "-A"]);
        git(repo, &["commit", "-qm", "base"]);

        let err = fetch_diff(repo, &DiffSource::Ref("no-such-ref".to_owned()))
            .await
            .expect_err("bogus ref must fail");
        match err {
            RediffError::Git(message) => assert!(message.contains("fatal"), "{message}"),
            other => panic!("expected a Git error, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn fetch_diff_fails_outside_a_repo() {
        let dir = tempfile::tempdir().expect("temp dir");
        let err = fetch_diff(dir.path(), &DiffSource::Ref("HEAD".to_owned()))
            .await
            .expect_err("not a git repo must fail");
        assert!(matches!(err, RediffError::Git(_)), "{err:?}");
    }
}