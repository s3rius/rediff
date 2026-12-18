//! Read-only git access: repo root resolution, diff fetching, and
//! untracked-file synthesis.
//!
//! Everything here reads only — the tool never modifies repository state.

use std::path::{Path, PathBuf};

use tokio::process::Command;

use crate::error::RediffError;

/// The repository root of `dir`: `git rev-parse --show-toplevel`.
///
/// Diff paths are repo-root-relative and the routing walks root markers up
/// to the root, so an invocation from a subdirectory resolves to the top
/// level first.
pub async fn repo_root(dir: &Path) -> Result<PathBuf, RediffError> {
    let stdout = run_git(dir, &["rev-parse", "--show-toplevel"]).await?;
    Ok(PathBuf::from(String::from_utf8_lossy(&stdout).trim()))
}

/// Per-file read cap for untracked synthesis: one file larger than this is
/// skipped with a warning instead of read whole into memory. The token gate
/// bounds the *diff*, but it runs after this stage — without a cap here, a
/// single huge untracked file could OOM the run before the gate is ever
/// consulted. Generous on purpose: real source files stay far below it.
const MAX_UNTRACKED_BYTES: u64 = 32 * 1024 * 1024;

/// The hardening flags every diff fetch passes explicitly, so no
/// gitconfig setting can alter the result:
///
/// * `--no-ext-diff` — an external diff tool (`diff.external`, e.g. difft)
///   would replace the unified diff entirely.
/// * `--no-textconv` — a text conversion (`diff.*.textconv`) would
///   silently rewrite the hunk content.
/// * `--src-prefix=a/ --dst-prefix=b/` — `diff.mnemonicprefix` /
///   `diff.noprefix` would rewrite the `a/`/`b/` prefixes that the
///   synthesized additions and the parser rely on.
///
/// Rename detection rides along (`-M --find-renames`). The hunk context is
/// never here: every caller passes `--unified` explicitly.
const DIFF_HARDENING: [&str; 6] = [
    "--no-ext-diff",
    "--no-textconv",
    "--src-prefix=a/",
    "--dst-prefix=b/",
    "-M",
    "--find-renames",
];

/// Git itself refuses ref names starting with `-`; passed through, one
/// would be re-interpreted as a git flag rather than a revision. Fail
/// with a clear message instead of letting git guess.
fn ensure_ref(reference: &str) -> Result<(), RediffError> {
    if reference.starts_with('-') {
        return Err(RediffError::Git(
            "the git reference must not start with `-`".to_owned(),
        ));
    }
    Ok(())
}

/// Fetch the raw diff for `reference` against the working tree: `git diff
/// <ref>` plus synthesized whole-file additions for untracked files.
///
/// The working tree vs `<ref>` bundles committed + staged + unstaged
/// changes — the range mode was deliberately dropped; LSP resolution needs
/// the post-change state on disk, i.e. the working tree. For the
/// ref-vs-ref comparison — a branch review's committed diff — use
/// [`fetch_branch_diff`].
///
/// The result is raw git-diff text — exported for the frontend's cache
/// key (the split result is cached under a digest of it); parsing happens
/// inside [`Splitter::split`](crate::Splitter::split). The invocation is
/// hardened against the user's gitconfig via [`DIFF_HARDENING`].
///
/// The hunk context is git's default (three unchanged lines, or whatever
/// `diff.context` says): use [`fetch_diff_with_context`] for a widened one.
pub async fn fetch_diff(repo: &Path, reference: &str) -> Result<String, RediffError> {
    fetch_diff_inner(repo, reference, None).await
}

/// Fetch the committed diff between `base` and `branch`: the three-dot
/// range — everything `branch` carries since the two diverged, with
/// `context` unchanged lines around each change.
///
/// What `base` did since the branching point is ignored. This is the
/// ref-vs-ref review mode: both sides are commits, so the working tree
/// plays no role — and no untracked synthesis runs either, an untracked
/// file belonging to neither side of the comparison. The invocation
/// carries the same hardening as [`fetch_diff`] ([`DIFF_HARDENING`]),
/// like [`fetch_diff_with_context`].
pub async fn fetch_branch_diff(
    repo: &Path,
    base: &str,
    branch: &str,
    context: usize,
) -> Result<String, RediffError> {
    ensure_ref(base)?;
    ensure_ref(branch)?;
    let unified = format!("--unified={context}");
    let range = format!("{base}...{branch}");
    let mut args: Vec<&str> = vec!["diff"];
    args.extend(DIFF_HARDENING);
    args.push(&unified);
    args.push(&range);
    let stdout = run_git(repo, &args).await?;
    // The same lossy conversion as [`fetch_diff_inner`]: git escapes the
    // paths, but file *content* bytes can still be invalid UTF-8.
    Ok(String::from_utf8_lossy(&stdout).into_owned())
}

/// Like [`fetch_diff`], but every hunk carries `context` unchanged lines
/// around its changes (`git diff --unified=<context>`) instead of git's
/// default three.
///
/// The context is passed explicitly like every other output-shaping flag,
/// so `diff.context` cannot alter it either. Review frontends want this:
/// a diff viewer that folds unchanged lines beyond its context count
/// behind disclosure buttons has nothing to fold when the patch carries
/// only the default three — the buttons the reviewer reveals more with
/// only exist when the patch carries more than the viewer shows.
pub async fn fetch_diff_with_context(
    repo: &Path,
    reference: &str,
    context: usize,
) -> Result<String, RediffError> {
    fetch_diff_inner(repo, reference, Some(context)).await
}

/// The shared body of both fetchers: the hardened `git diff` invocation —
/// `unified` set to `Some(lines)` widens every hunk with `--unified`,
/// `None` leaves git's default — plus the untracked synthesis.
async fn fetch_diff_inner(
    repo: &Path,
    reference: &str,
    unified: Option<usize>,
) -> Result<String, RediffError> {
    ensure_ref(reference)?;

    let unified = unified.map(|lines| format!("--unified={lines}"));
    let mut args: Vec<&str> = vec!["diff"];
    args.extend(DIFF_HARDENING);
    args.extend(unified.as_deref());
    args.push(reference);
    let stdout = run_git(repo, &args).await?;
    // Git escapes non-ASCII paths in patch output (`core.quotePath`), but file
    // *content* bytes can still be invalid UTF-8. Lossy-convert instead of
    // failing the whole run: the affected hunk visibly carries replacement
    // characters rather than silently corrupting anything.
    let mut diff = String::from_utf8_lossy(&stdout).into_owned();

    for path in untracked_files(repo).await? {
        let addition = synthesize_addition(repo, &path).await?;
        // An empty synthesis is the skip path: an oversized file, warned
        // about inside — it must not contribute a stray separator either.
        if addition.is_empty() {
            continue;
        }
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
/// whole-file addition from `/dev/null`. The shapes match git's
/// canonical output (verified against git 2.56) — except for the
/// `index <old>..<new>` line, which is informational; computing blob IDs
/// would mean hashing every untracked file for zero functional value.
///
/// Two guards keep the synthesis from becoming a liability. A symlink is
/// recorded the way git records it — mode `120000`, the link *target* as
/// content — and never read through: following one could pull a foreign
/// file's contents (credentials, say) into the diff, the cache, and the
/// output. And a file over [`MAX_UNTRACKED_BYTES`] is skipped with a
/// warning instead of read whole into memory. An empty result is the skip
/// signal.
async fn synthesize_addition(repo: &Path, path: &Path) -> Result<String, RediffError> {
    let full_path = repo.join(path);
    // One stat, never following links: both the symlink case and the mode
    // read from this metadata.
    let meta = tokio::fs::symlink_metadata(&full_path)
        .await
        .map_err(|err| {
            RediffError::Git(format!(
                "cannot stat untracked file `{}`: {err}",
                path.display()
            ))
        })?;
    let path_display = path.display();

    if meta.file_type().is_symlink() {
        // Git's shape for a new symlink: mode 120000, one content line —
        // the link target. A target that is not valid UTF-8 gets the
        // binary marker form, like any other non-text content.
        let target = tokio::fs::read_link(&full_path).await.map_err(|err| {
            RediffError::Git(format!(
                "cannot read untracked symlink `{}`: {err}",
                path.display()
            ))
        })?;
        let header =
            format!("diff --git a/{path_display} b/{path_display}\nnew file mode 120000\n");
        let Ok(target) = target.into_string() else {
            return Ok(format!(
                "{header}Binary files /dev/null and b/{path_display} differ\n"
            ));
        };
        return Ok(format!(
            "{header}--- /dev/null\n+++ b/{path_display}\n@@ -0,0 +1 @@\n+{target}\n"
        ));
    }

    if meta.len() > MAX_UNTRACKED_BYTES {
        tracing::warn!(
            "skipping untracked `{}` — {} bytes exceed the {}-byte cap",
            path.display(),
            meta.len(),
            MAX_UNTRACKED_BYTES
        );
        return Ok(String::new());
    }

    let mode = file_mode(&meta);
    let header = format!("diff --git a/{path_display} b/{path_display}\nnew file mode {mode}\n");
    let content = tokio::fs::read(&full_path).await.map_err(|err| {
        RediffError::Git(format!(
            "cannot read untracked file `{}`: {err}",
            path.display()
        ))
    })?;

    let Ok(text) = std::str::from_utf8(&content) else {
        // Invalid UTF-8 cannot flow through the `String`-bound pipeline;
        // it gets the marker form git uses for binary files.
        return Ok(format!(
            "{header}Binary files /dev/null and b/{path_display} differ\n"
        ));
    };
    if content.contains(&0) {
        // NUL byte: git's binary heuristic.
        return Ok(format!(
            "{header}Binary files /dev/null and b/{path_display} differ\n"
        ));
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

    let mut diff = format!("{header}--- /dev/null\n+++ b/{path_display}\n@@ -0,0 {range} @@\n");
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
#[cfg(unix)]
fn file_mode(meta: &std::fs::Metadata) -> &'static str {
    use std::os::unix::fs::PermissionsExt;
    if meta.permissions().mode() & 0o111 != 0 {
        "100755"
    } else {
        "100644"
    }
}

/// The `new file mode` value: no Unix permission bits to inspect; git
/// would report 100644 too.
#[cfg(not(unix))]
fn file_mode(_meta: &std::fs::Metadata) -> &'static str {
    "100644"
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use tempfile::TempDir;

    use super::*;
    use crate::testutil::git;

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

        let diff = fetch_diff(repo, "HEAD").await.expect("fetch succeeds");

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
            synthesize_addition(repo, Path::new("empty.txt"))
                .await
                .expect("synth"),
            "diff --git a/empty.txt b/empty.txt\nnew file mode 100644\n"
        );
        // Single line: git omits the `,1` count.
        assert_eq!(
            synthesize_addition(repo, Path::new("one.txt"))
                .await
                .expect("synth"),
            "diff --git a/one.txt b/one.txt\nnew file mode 100644\n\
             --- /dev/null\n\
             +++ b/one.txt\n\
             @@ -0,0 +1 @@\n\
             +one\n"
        );
        assert_eq!(
            synthesize_addition(repo, Path::new("many.txt"))
                .await
                .expect("synth"),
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
            synthesize_addition(repo, Path::new("no-nl.txt"))
                .await
                .expect("synth"),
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
                synthesize_addition(repo, Path::new(name))
                    .await
                    .expect("synth"),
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
        std::fs::set_permissions(
            repo.join("script.sh"),
            std::fs::Permissions::from_mode(0o755),
        )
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
    async fn fetch_diff_with_context_widens_the_hunks() {
        use std::fmt::Write as _;

        let dir = init_repo();
        let repo = dir.path();

        // Thirty lines, the middle one changed in the working tree.
        let mut base = String::new();
        for n in 1..=30 {
            writeln!(base, "line {n}").expect("writing into a String");
        }
        std::fs::write(repo.join("f.txt"), &base).expect("write base");
        git(repo, &["add", "-A"]);
        git(repo, &["commit", "-qm", "base"]);
        let mut changed = String::new();
        for n in 1..=30 {
            if n == 15 {
                writeln!(changed, "CHANGED").expect("writing into a String");
            } else {
                writeln!(changed, "line {n}").expect("writing into a String");
            }
        }
        std::fs::write(repo.join("f.txt"), changed).expect("write change");

        // git's default: three unchanged lines around the change. The
        // assertions are newline-delimited — the bare text also appears
        // in the hunk header's enclosing scope (`@@ … @@ line 11`).
        let default = fetch_diff(repo, "HEAD").await.expect("fetch");
        assert!(default.contains("\n line 12\n"), "{default}");
        assert!(default.contains("\n line 18\n"), "{default}");
        assert!(!default.contains("\n line 11\n"), "{default}");

        // The widened fetch carries twenty on each side — enough for a
        // viewer folding at three to offer its reveal disclosures.
        let wide = fetch_diff_with_context(repo, "HEAD", 20)
            .await
            .expect("fetch with context");
        assert!(wide.contains("\n line 1\n"), "{wide}");
        assert!(wide.contains("\n line 30\n"), "{wide}");
    }

    #[tokio::test]
    async fn fetch_diff_fails_on_bad_ref() {
        let dir = init_repo();
        let repo = dir.path();
        write(repo, "f.txt", "x\n");
        git(repo, &["add", "-A"]);
        git(repo, &["commit", "-qm", "base"]);

        let err = fetch_diff(repo, "no-such-ref")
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
        let err = fetch_diff(dir.path(), "HEAD")
            .await
            .expect_err("not a git repo must fail");
        assert!(matches!(err, RediffError::Git(_)), "{err:?}");
    }

    #[tokio::test]
    async fn repo_root_resolves_from_a_subdirectory() {
        let dir = init_repo();
        std::fs::create_dir_all(dir.path().join("nested")).expect("dirs");
        // An invocation from a subdirectory resolves to the top level.
        let root = repo_root(&dir.path().join("nested")).await.expect("root");
        // Canonicalize both sides: temp dirs can carry symlinked paths
        // (macOS `/tmp`), and git resolves them itself.
        assert_eq!(
            root.canonicalize().expect("canon"),
            dir.path().canonicalize().expect("canon")
        );
    }

    #[tokio::test]
    async fn a_ref_starting_with_a_dash_is_refused() {
        // Git would re-interpret a dash-leading ref as one of its own
        // flags; rediff refuses it with a clear message instead.
        let dir = init_repo();
        let err = fetch_diff(dir.path(), "--cached")
            .await
            .expect_err("dash refs are refused");
        assert!(matches!(err, RediffError::Git(_)), "{err:?}");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn untracked_symlinks_are_recorded_never_read_through() {
        let dir = init_repo();
        let repo = dir.path();
        write(repo, "f.txt", "x\n");
        git(repo, &["add", "-A"]);
        git(repo, &["commit", "-qm", "base"]);

        // A secret file outside the repo and an untracked symlink pointing
        // at it: synthesis must record the link the way git does (mode
        // 120000, the target as content) and never follow it into the
        // secret's contents.
        let outside = tempfile::tempdir().expect("outside dir");
        let secret = outside.path().join("secret.txt");
        std::fs::write(&secret, "hunter2\n").expect("write secret");
        std::os::unix::fs::symlink(&secret, repo.join("leak.txt")).expect("symlink");

        let diff = fetch_diff(repo, "HEAD").await.expect("fetch");

        assert!(diff.contains("new file mode 120000"), "{diff}");
        assert!(
            diff.contains(&format!("+{}", secret.display())),
            "the link target rides as content: {diff}"
        );
        assert!(
            !diff.contains("hunter2"),
            "the target's contents must never leak: {diff}"
        );
    }

    #[tokio::test]
    async fn oversized_untracked_files_are_skipped() {
        let dir = init_repo();
        let repo = dir.path();
        write(repo, "f.txt", "x\n");
        git(repo, &["add", "-A"]);
        git(repo, &["commit", "-qm", "base"]);

        // `set_len` extends the file instantly (sparse on Unix): the cap
        // must fire on the stat — before any read — so the run never
        // allocates the file's size.
        let huge = std::fs::File::create(repo.join("huge.txt")).expect("create");
        huge.set_len(MAX_UNTRACKED_BYTES + 1).expect("extend");

        let diff = fetch_diff(repo, "HEAD").await.expect("fetch");
        assert!(!diff.contains("huge.txt"), "{diff}");
    }

    #[tokio::test]
    async fn fetch_branch_diff_covers_only_the_branch_side_since_divergence() {
        let dir = init_repo();
        let repo = dir.path();
        // The default branch name depends on the machine's gitconfig; pin it.
        git(repo, &["branch", "-M", "main"]);

        write(repo, "f.txt", "before\n");
        write(repo, "g.txt", "one\n");
        git(repo, &["add", "-A"]);
        git(repo, &["commit", "-qm", "base"]);

        // `feature` branches off and changes f.txt; `main` then moves on
        // with g.txt — past the branching point.
        git(repo, &["checkout", "-qb", "feature"]);
        write(repo, "f.txt", "after\n");
        git(repo, &["commit", "-qam", "feature"]);
        git(repo, &["checkout", "-q", "main"]);
        write(repo, "g.txt", "two\n");
        git(repo, &["commit", "-qam", "main moves on"]);

        // The three-dot range carries the branch's change and nothing of
        // main's post-branching one.
        let diff = fetch_branch_diff(repo, "main", "feature", 3)
            .await
            .expect("fetch");
        assert!(diff.contains("diff --git a/f.txt b/f.txt"), "{diff}");
        assert!(diff.contains("+after"), "{diff}");
        assert!(!diff.contains("g.txt"), "{diff}");
    }

    #[tokio::test]
    async fn fetch_branch_diff_synthesizes_no_untracked_files() {
        let dir = init_repo();
        let repo = dir.path();
        git(repo, &["branch", "-M", "main"]);
        write(repo, "f.txt", "before\n");
        git(repo, &["add", "-A"]);
        git(repo, &["commit", "-qm", "base"]);
        git(repo, &["checkout", "-qb", "feature"]);
        write(repo, "f.txt", "after\n");
        git(repo, &["commit", "-qam", "feature"]);

        // An untracked file in the working tree belongs to neither side
        // of a ref-vs-ref comparison — unlike [`fetch_diff`], it stays out.
        write(repo, "untracked.txt", "fresh\n");
        let diff = fetch_branch_diff(repo, "main", "feature", 3)
            .await
            .expect("fetch");
        assert!(diff.contains("+after"), "{diff}");
        assert!(!diff.contains("untracked.txt"), "{diff}");
    }

    #[tokio::test]
    async fn fetch_branch_diff_refuses_dash_refs() {
        // The guard fires before git runs: no repo needed.
        let dir = tempfile::tempdir().expect("temp dir");
        let repo = dir.path();
        for (base, branch) in [("--cached", "main"), ("main", "--cached")] {
            let err = fetch_branch_diff(repo, base, branch, 3)
                .await
                .expect_err("dash refs are refused");
            assert!(matches!(err, RediffError::Git(_)), "{err:?}");
        }
    }
}
